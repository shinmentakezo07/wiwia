//! Port of `wiwi/auth/users.py` — user accounts + signed session cookies.
//!
//! No ORM; raw DDL (SQLite + Postgres), dependency-free password hashing.
//! Sessions are stateless signed cookies; a users-row lookup per guarded
//! request validates the user still exists and is enabled.

use std::sync::OnceLock;

use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::service::parse_py_float;
use crate::{ct_eq, epoch_now, hex_decode, hex_encode, py_strip, AuthError, Db, SqlVal};

pub const PBKDF2_ITERS: u32 = 200_000;
pub const SESSION_TTL: f64 = 7.0 * 24.0 * 3600.0; // 7 days, seconds
/// Session lifetime is *sliding*: once a cookie has lived this long, every
/// response re-signs it with a fresh SESSION_TTL (round 193). Without this an
/// active Playground user hit a hard 401 a week after login — there was no
/// refresh endpoint and no renewal path anywhere, so the only recovery was a
/// manual re-login. Half the TTL keeps renewal invisible mid-life while still
/// leaving a full half-TTL grace if the user pauses.
pub const SESSION_RENEW_AFTER_S: f64 = SESSION_TTL / 2.0;
/// Cap password length so PBKDF2 cost stays bounded (see `create_user`).
const MAX_PASSWORD_LEN: usize = 1024;

/// Port of `USERS_DDL` — kept as the single constant so `AuthService.startup`
/// and `UserService.startup` can never drift into different shapes.
pub const USERS_DDL: &str = "
CREATE TABLE IF NOT EXISTS users (
  id TEXT PRIMARY KEY,
  username TEXT UNIQUE NOT NULL,
  password_hash TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'user',
  disabled INTEGER NOT NULL DEFAULT 0,
  created_at DOUBLE PRECISION NOT NULL,
  updated_at DOUBLE PRECISION NOT NULL
);
";

/// Port of `UserInfo`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserInfo {
    pub id: String,
    pub username: String,
    /// "user" | "admin"
    pub role: String,
    pub disabled: bool,
}

/// The fixed-shape dict `list_users`/`patch`/`_one` return in Python
/// (`{"id", "username", "role", "disabled", "created_at"}`), as a typed
/// record so the admin JSON projection keeps its exact keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub role: String,
    pub disabled: bool,
    pub created_at: f64,
}

impl Db {
    /// Port of `widen_pg_floats` — widen 4-byte `REAL` columns to
    /// `DOUBLE PRECISION` on Postgres.
    ///
    /// A DDL shared by both dialects cannot spell a float column `REAL`:
    /// SQLite maps that to an 8-byte float, but Postgres maps it to
    /// **float4**. Every `time.time()` column is ~1.79e9, where a float4's
    /// ULP is 128 s, so all rows created within the same ~2-minute block
    /// shared one timestamp and `ORDER BY created_at DESC` was arbitrary —
    /// `expire_keys` could retire the key an owner was actively using. Sums
    /// stored in a float4 also floor: `1000.0 + 20 * 1e-6` still read back as
    /// `1000.0` (round 108).
    ///
    /// Only Postgres needs this (SQLite's REAL is already 8 bytes) and only
    /// for databases created before the DDL said `DOUBLE PRECISION` — the
    /// type is read from the catalog first, so an up-to-date table is left
    /// alone.
    pub async fn widen_pg_floats(&self, table: &str, columns: &[&str]) -> Result<(), sqlx::Error> {
        if !self.is_pg() {
            return Ok(());
        }
        let rows = self
            .fetch_all(
                "SELECT column_name FROM information_schema.columns\
                 \x20WHERE table_schema = current_schema() AND table_name = :t\
                 \x20AND data_type = 'real'",
                &[("t", SqlVal::text(table))],
            )
            .await?;
        for row in rows {
            let col = row.text(0)?;
            // `col` comes from the catalog, not from caller input.
            if columns.contains(&col.as_str()) {
                self.execute(
                    &format!("ALTER TABLE {table} ALTER COLUMN {col} TYPE double precision"),
                    &[],
                )
                .await?;
            }
        }
        Ok(())
    }
}

fn user_id() -> String {
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    format!("u{}", hex_encode(&b))
}

// -- password hashing ---------------------------------------------------------

/// PBKDF2-HMAC-SHA256 with a 32-byte output (Python's
/// `hashlib.pbkdf2_hmac("sha256", ...)` with `dklen=None` defaults to the
/// hash's digest size). Hand-rolled over the workspace `hmac`/`sha2` crates.
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iters: u32) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(password).expect("HMAC accepts any key length");
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    let mut u = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&u);
    for _ in 1..iters {
        let mut mac =
            <Hmac<Sha256> as Mac>::new_from_slice(password).expect("HMAC accepts any key length");
        mac.update(&u);
        u = mac.finalize().into_bytes();
        for (o, x) in out.iter_mut().zip(u.iter()) {
            *o ^= *x;
        }
    }
    out
}

/// Port of `hash_password` — `pbkdf2_sha256$iters$salt_hex$hash_hex`.
///
/// Python raises ValueError on a non-string password (AUDIT #80); here the
/// parameter type makes that unrepresentable.
pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let h = pbkdf2_sha256(password.as_bytes(), &salt, PBKDF2_ITERS);
    format!(
        "pbkdf2_sha256${PBKDF2_ITERS}${}${}",
        hex_encode(&salt),
        hex_encode(&h)
    )
}

/// Port of `verify_password` — False on any malformed stored value.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 {
        return false;
    }
    let (algo, iters, salt_hex, hash_hex) = (parts[0], parts[1], parts[2], parts[3]);
    if algo != "pbkdf2_sha256" {
        return false;
    }
    let salt = match hex_decode(salt_hex) {
        Some(s) => s,
        None => return false,
    };
    let expected = match hex_decode(hash_hex) {
        Some(h) => h,
        None => return false,
    };
    let iters = match parse_py_iters(iters) {
        Some(i) => i,
        None => return false,
    };
    let computed = pbkdf2_sha256(password.as_bytes(), &salt, iters);
    ct_eq(&computed, &expected)
}

/// Python `int(iters)` bounded to OpenSSL `pbkdf2_hmac`'s `int` range:
/// accepts surrounding Python whitespace, a leading `+` and single
/// underscores between digits, and rejects `0`/negative counts (which
/// OpenSSL rejects with ValueError — previously `iters = 0` fell into
/// `for _ in 1..iters` and computed a 1-iteration hash) and values above
/// `i32::MAX` (which OpenSSL rejects with OverflowError).
fn parse_py_iters(s: &str) -> Option<u32> {
    let t = py_strip(s);
    let digits = t.strip_prefix('+').unwrap_or(t);
    let bytes = digits.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut cleaned = String::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'_' {
            if i == 0
                || !bytes[i - 1].is_ascii_digit()
                || !bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
            {
                return None;
            }
            continue;
        }
        if !b.is_ascii_digit() {
            return None;
        }
        cleaned.push(b as char);
    }
    let n: u32 = cleaned.parse().ok()?;
    if n == 0 || n > i32::MAX as u32 {
        return None;
    }
    Some(n)
}

/// A real PBKDF2 record at the production cost, used to burn the same work
/// for a username that does not exist. Without it `UserService::verify`
/// short-circuited on the missing row and returned after one indexed SELECT,
/// while an existing user paid 200k PBKDF2 iterations first — a ~46 ms / 30x
/// difference that let an unauthenticated attacker enumerate the username
/// space and aim credential stuffing at confirmed accounts (AUDIT #223). The
/// password is random and never matches, so the result is always False; only
/// the *cost* is equalized. (Python computes this at import time; here it is
/// computed once on first use — same one-time cost.)
fn dummy_password_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        use rand::RngCore;
        let mut b = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut b);
        let pw = hex_encode(&b);
        hash_password(&pw)
    })
}

/// Port of `burn_dummy_verify` — spend the same work as a real verify, for a
/// non-existent account.
pub fn burn_dummy_verify(password: &str) {
    let _ = verify_password(password, dummy_password_hash());
}

// -- session cookie signing ---------------------------------------------------

/// Port of `_hkdf` — extract+expand a key via HMAC-SHA256 (RFC 5869,
/// single-block).
fn hkdf(ikm: &str) -> [u8; 32] {
    let prk = <Hmac<Sha256> as Mac>::new_from_slice(b"wiwi-session-hkdf-salt")
        .expect("HMAC accepts any key length")
        .chain_update(ikm.as_bytes())
        .finalize()
        .into_bytes();
    let mut out = [0u8; 32];
    let expanded = <Hmac<Sha256> as Mac>::new_from_slice(&prk)
        .expect("HMAC accepts any key length")
        .chain_update(b"session")
        .finalize()
        .into_bytes();
    out.copy_from_slice(&expanded);
    out
}

/// Port of `sign_session` — `"uid.role.expires.sig"`.
pub fn sign_session(secret: &str, uid: &str, role: &str, expires: f64) -> String {
    let key = hkdf(secret);
    let payload = format!("{uid}.{role}.{expires:.0}");
    let sig = <Hmac<Sha256> as Mac>::new_from_slice(&key)
        .expect("HMAC accepts any key length")
        .chain_update(payload.as_bytes())
        .finalize()
        .into_bytes();
    format!("{payload}.{}", hex_encode(&sig))
}

/// Port of `verify_session` — `Some((uid, role, expires))` or None.
pub fn verify_session(secret: &str, token: &str) -> Option<(String, String, f64)> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let (uid, role, exp, sig) = (parts[0], parts[1], parts[2], parts[3]);
    let key = hkdf(secret);
    let expected = <Hmac<Sha256> as Mac>::new_from_slice(&key)
        .expect("HMAC accepts any key length")
        .chain_update(format!("{uid}.{role}.{exp}").as_bytes())
        .finalize()
        .into_bytes();
    // Python: `hmac.compare_digest(sig, expected)` where `expected` is
    // `hexdigest()` — a case-sensitive comparison of the *hex strings*, so an
    // uppercase-hex signature must NOT verify even though it decodes to the
    // same bytes. Comparing hex strings also sidesteps non-hex input cleanly.
    let expected_hex = hex_encode(&expected);
    if !ct_eq(sig.as_bytes(), expected_hex.as_bytes()) {
        return None;
    }
    // Python `float(exp)` strips Python whitespace and allows `_` between
    // digits; `str::parse::<f64>` accepts neither.
    let expires = parse_py_float(exp)?;
    if expires <= epoch_now() {
        return None;
    }
    Some((uid.to_string(), role.to_string(), expires))
}

// -- service ------------------------------------------------------------------

/// Port of `_validate_username`.
///
/// Python's isinstance check (AUDIT #80) is enforced by the parameter type.
fn validate_username(username: &str) -> Result<String, AuthError> {
    let u = py_strip(username).to_lowercase();
    let len = u.chars().count();
    if !(3..=32).contains(&len) {
        return Err(AuthError::Invalid(
            "username must be 3-32 chars [a-zA-Z0-9_-]".to_string(),
        ));
    }
    let ok = u
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        return Err(AuthError::Invalid(
            "username must be 3-32 chars [a-zA-Z0-9_-]".to_string(),
        ));
    }
    Ok(u)
}

/// Port of `UserService`.
pub struct UserService {
    pub(crate) db: Db,
    /// Kept for parity with the Python attribute; the cookie sign/verify
    /// helpers are stateless free functions.
    #[allow(dead_code)]
    secret: String,
}

impl UserService {
    /// The cookie-signing secret (the Python reads `state.users._secret`).
    pub fn session_secret(&self) -> &str {
        &self.secret
    }

    pub fn new(db: Db, session_secret: impl Into<String>) -> Self {
        UserService {
            db,
            secret: session_secret.into(),
        }
    }

    pub async fn startup(&self) -> Result<(), AuthError> {
        self.db.execute(USERS_DDL, &[]).await?;
        self.db
            .execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_users_username ON users(username)",
                &[],
            )
            .await?;
        if self.db.is_pg() {
            // Postgres-only: databases created before USERS_DDL said
            // DOUBLE PRECISION have these as 4-byte REAL (round 108).
            self.db
                .widen_pg_floats("users", &["created_at", "updated_at"])
                .await?;
        }
        Ok(())
    }

    pub async fn create_user(&self, username: &str, password: &str) -> Result<UserInfo, AuthError> {
        let uname = validate_username(username)?;
        let plen = password.chars().count();
        if plen < 8 {
            return Err(AuthError::Invalid(
                "password must be at least 8 characters".to_string(),
            ));
        }
        // The upper bound matters as much as the lower one: PBKDF2 cost scales
        // with input length, so an unbounded password is a CPU-exhaustion
        // vector on an endpoint that needs no authentication.
        if plen > MAX_PASSWORD_LEN {
            return Err(AuthError::Invalid(format!(
                "password must be at most {MAX_PASSWORD_LEN} characters"
            )));
        }
        let uid = user_id();
        let now = epoch_now();
        // Same ~75 ms of blocking CPU as verify(), and public signup needs no
        // authentication at all (AUDIT #362). Hashed before the transaction
        // opens so the loop is free for the DB round trip too.
        let pw = password.to_string();
        let pw_hash = tokio::task::spawn_blocking(move || hash_password(&pw))
            .await
            .expect("join error");
        let res = self
            .db
            .execute(
                "INSERT INTO users (id, username, password_hash, role, disabled, created_at, updated_at)\
                 \x20VALUES (:id, :u, :h, 'user', 0, :t, :t)",
                &[
                    ("id", SqlVal::text(&uid)),
                    ("u", SqlVal::text(&uname)),
                    ("h", SqlVal::text(pw_hash)),
                    ("t", SqlVal::real(now)),
                ],
            )
            .await;
        match res {
            Err(e) if crate::is_unique_violation(&e) => {
                Err(AuthError::Invalid("username already taken".to_string()))
            }
            Err(e) => Err(e.into()),
            Ok(_) => Ok(UserInfo {
                id: uid,
                username: uname,
                role: "user".to_string(),
                disabled: false,
            }),
        }
    }

    pub async fn verify(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<UserInfo>, AuthError> {
        let uname = validate_username(username)?;
        let row = self
            .db
            .fetch_optional(
                "SELECT id, password_hash, role, disabled FROM users WHERE username = :u",
                &[("u", SqlVal::text(&uname))],
            )
            .await?;
        let Some(row) = row else {
            // Burn the same PBKDF2 work a real account would, so the response
            // time does not reveal whether the username exists (AUDIT #223).
            // Off-thread for the same reason as the real verify below.
            let pw = password.to_string();
            let _ = tokio::task::spawn_blocking(move || burn_dummy_verify(&pw)).await;
            return Ok(None);
        };
        // 200k PBKDF2 iterations is ~75 ms of pure CPU. Called inline it froze
        // the event loop for that whole window, stalling every other request
        // in flight — including in-progress streaming completions — on two
        // unauthenticated endpoints (AUDIT #362). Same remedy as
        // estimate_tokens_async (AUDIT #33) and the journal FS I/O (#105).
        let stored = row.text(1)?;
        let pw = password.to_string();
        let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &stored))
            .await
            .unwrap_or(false);
        if !ok {
            return Ok(None);
        }
        Ok(Some(UserInfo {
            id: row.text(0)?,
            username: uname,
            role: row.text(2)?,
            disabled: row.opt_int(3)?.unwrap_or(0) != 0,
        }))
    }

    pub async fn get(&self, uid: &str) -> Result<Option<UserInfo>, AuthError> {
        let row = self
            .db
            .fetch_optional(
                "SELECT id, username, role, disabled FROM users WHERE id = :id",
                &[("id", SqlVal::text(uid))],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(UserInfo {
            id: row.text(0)?,
            username: row.text(1)?,
            role: row.text(2)?,
            disabled: row.opt_int(3)?.unwrap_or(0) != 0,
        }))
    }

    pub async fn list_users(&self) -> Result<Vec<UserRecord>, AuthError> {
        let rows = self
            .db
            .fetch_all(
                "SELECT id, username, role, disabled, created_at FROM users ORDER BY created_at DESC",
                &[],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(UserRecord {
                id: r.text(0)?,
                username: r.text(1)?,
                role: r.text(2)?,
                disabled: r.opt_int(3)?.unwrap_or(0) != 0,
                created_at: r.real(4)?,
            });
        }
        Ok(out)
    }

    /// Port of `patch` — absent = unchanged.
    pub async fn patch(
        &self,
        uid: &str,
        role: Option<&str>,
        disabled: Option<bool>,
    ) -> Result<Option<UserRecord>, AuthError> {
        let mut sets: Vec<&str> = Vec::new();
        let mut params: Vec<(&str, SqlVal)> = Vec::new();
        if let Some(role) = role {
            if role != "user" && role != "admin" {
                return Err(AuthError::Invalid(
                    "role must be 'user' or 'admin'".to_string(),
                ));
            }
            sets.push("role = :role");
            params.push(("role", SqlVal::text(role)));
        }
        if let Some(d) = disabled {
            sets.push("disabled = :d");
            params.push(("d", SqlVal::int(d as i64)));
        }
        if sets.is_empty() {
            return self.one(uid).await;
        }
        params.push(("t", SqlVal::real(epoch_now())));
        params.push(("id", SqlVal::text(uid)));
        self.db
            .execute(
                &format!(
                    "UPDATE users SET {}, updated_at = :t WHERE id = :id",
                    sets.join(", ")
                ),
                &params,
            )
            .await?;
        self.one(uid).await
    }

    /// Port of `_one` — the single-row projection behind `patch`.
    async fn one(&self, uid: &str) -> Result<Option<UserRecord>, AuthError> {
        let row = self
            .db
            .fetch_optional(
                "SELECT id, username, role, disabled, created_at FROM users WHERE id = :id",
                &[("id", SqlVal::text(uid))],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(UserRecord {
            id: row.text(0)?,
            username: row.text(1)?,
            role: row.text(2)?,
            disabled: row.opt_int(3)?.unwrap_or(0) != 0,
            created_at: row.real(4)?,
        }))
    }

    pub async fn count_admins(&self) -> Result<i64, AuthError> {
        let row = self
            .db
            .fetch_optional(
                "SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled = 0",
                &[],
            )
            .await?;
        Ok(row.map(|r| r.int(0)).transpose()?.unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mem_db() -> Db {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        Db::Sqlite(pool)
    }

    async fn svc() -> UserService {
        let s = UserService::new(mem_db().await, "test-secret");
        s.startup().await.unwrap();
        s
    }

    // -- passwords ------------------------------------------------------------

    #[test]
    fn password_hash_roundtrip() {
        let h = hash_password("hunter2long");
        let parts: Vec<&str> = h.split('$').collect();
        assert_eq!(parts[0], "pbkdf2_sha256");
        assert_eq!(parts[1], "200000");
        assert_eq!(parts[2].len(), 32, "16-byte salt as hex");
        assert_eq!(parts[3].len(), 64, "32-byte digest as hex");
        assert!(verify_password("hunter2long", &h));
        assert!(!verify_password("wrong", &h));
    }

    #[test]
    fn verify_password_rejects_malformed_stored_values() {
        assert!(!verify_password("pw", "garbage"));
        assert!(!verify_password("pw", "a$b$c$d"));
        assert!(!verify_password("pw", "pbkdf2_sha256$20000$zz$00"));
        assert!(!verify_password("pw", "pbkdf2_sha256$abc$salt$hash"));
    }

    #[test]
    fn verify_password_matches_python_pbkdf2_reference_vector() {
        // Python: hashlib.pbkdf2_hmac("sha256", b"password", b"salt", 200_000).hex()
        let stored = "pbkdf2_sha256$200000$73616c74$\
                      ca64cfe28ca5559c62fba4afcb19f26889a67d5b135e571bffb087647e01becd";
        assert!(verify_password("password", stored));
        assert!(!verify_password("Password", stored));
    }

    #[test]
    fn verify_password_iteration_and_hex_parity_edges() {
        let salt_hex = hex_encode(b"salt");
        // Python pbkdf2_hmac rejects iterations=0 with ValueError; it must
        // never verify as a 1-iteration hash (the old `1..iters` loop bug).
        let one_iter = hex_encode(&pbkdf2_sha256(b"pw", b"salt", 1));
        assert!(!verify_password(
            "pw",
            &format!("pbkdf2_sha256$0${salt_hex}${one_iter}")
        ));
        assert!(!verify_password(
            "pw",
            &format!("pbkdf2_sha256$-1${salt_hex}${one_iter}")
        ));
        assert!(!verify_password(
            "pw",
            &format!("pbkdf2_sha256$2147483648${salt_hex}${one_iter}")
        ));

        // Python `int()` accepts whitespace, `+`, and `_` between digits, and
        // `bytes.fromhex` accepts ASCII whitespace between byte pairs.
        let expected = hex_encode(&pbkdf2_sha256(b"password", b"salt", 200_000));
        let flex = format!("pbkdf2_sha256$ +200_000 $ 73 61\n6c 74 ${expected}");
        assert!(verify_password("password", &flex));
        // Space inside a byte pair and non-ASCII whitespace are ValueError in fromhex.
        assert!(!verify_password(
            "password",
            &format!("pbkdf2_sha256$200000$7 3616c74${expected}")
        ));
        assert!(!verify_password(
            "password",
            &format!("pbkdf2_sha256$200000$73\u{00a0}61${expected}")
        ));
    }

    #[test]
    fn verify_session_rejects_uppercase_hex_and_accepts_python_float_exp() {
        let secret = "s3cret";
        let tok = sign_session(secret, "u1", "user", 2_000_000_000.0);
        let dot = tok.rfind('.').unwrap();
        let upper = format!("{}{}", &tok[..dot + 1], tok[dot + 1..].to_uppercase());
        assert!(
            verify_session(secret, &upper).is_none(),
            "hmac.compare_digest on hexdigest strings rejects uppercase hex"
        );

        // exp strings like " 2_000_000_000 " pass Python float() and contain
        // no '.', so the 4-field cookie shape is preserved.
        let exp = " 2_000_000_000 ";
        let payload = format!("u1.user.{exp}");
        let key = hkdf(secret);
        let sig = <Hmac<Sha256> as Mac>::new_from_slice(&key)
            .unwrap()
            .chain_update(payload.as_bytes())
            .finalize()
            .into_bytes();
        let cookie = format!("{payload}.{}", hex_encode(&sig));
        assert_eq!(
            verify_session(secret, &cookie),
            Some(("u1".to_string(), "user".to_string(), 2_000_000_000.0))
        );
    }

    #[test]
    fn burn_dummy_verify_costs_without_authenticating() {
        // must be False-shaped (never matches) and must not panic
        burn_dummy_verify("anything");
        burn_dummy_verify("");
    }

    // -- sessions --------------------------------------------------------------

    #[test]
    fn session_sign_verify_roundtrip() {
        let secret = "s3cret";
        let tok = sign_session(secret, "u1234567", "user", 4_000_000_000.0);
        assert_eq!(
            verify_session(secret, &tok),
            Some(("u1234567".to_string(), "user".to_string(), 4_000_000_000.0))
        );
    }

    #[test]
    fn session_rejects_tamper() {
        let secret = "s3cret";
        let tok = sign_session(secret, "u1", "user", 2_000_000_000.0);
        let tampered = format!(
            "{}{}",
            &tok[..tok.len() - 2],
            if &tok[tok.len() - 2..] != "00" {
                "00"
            } else {
                "11"
            }
        );
        assert!(verify_session(secret, &tampered).is_none());
        // a different secret must not validate either
        assert!(verify_session("other", &tok).is_none());
    }

    #[test]
    fn session_rejects_expired() {
        let secret = "s3cret";
        let tok = sign_session(secret, "u1", "user", 1.0);
        assert!(verify_session(secret, &tok).is_none());
    }

    // -- username/password validation ------------------------------------------

    #[test]
    fn username_validation_normalizes_and_bounds() {
        assert_eq!(validate_username("  Alice_1  ").unwrap(), "alice_1");
        assert_eq!(validate_username("\x1c Alice_1 \x1f").unwrap(), "alice_1");
        for bad in ["ab", "x".repeat(33).as_str(), "bad name", "naïve"] {
            assert!(validate_username(bad).is_err(), "{bad:?} must be rejected");
        }
        assert!(validate_username("a").is_err(), "too short");
    }

    // -- service ----------------------------------------------------------------

    #[tokio::test]
    async fn create_user_stores_and_verifies() {
        let svc = svc().await;
        let u = svc.create_user("alice", "password1").await.unwrap();
        assert_eq!(u.role, "user");
        assert!(!u.disabled);
        assert!(u.id.starts_with('u') && u.id.len() == 17);
        let again = svc.verify("alice", "password1").await.unwrap();
        assert!(again.is_some());
        assert_eq!(again.unwrap().id, u.id);
        assert!(svc.verify("alice", "nope").await.unwrap().is_none());
        // verify on a *missing* user burns the dummy cost and returns None
        assert!(svc
            .verify("ghost-user", "password1")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn create_user_rejects_bad_inputs() {
        let svc = svc().await;
        assert!(svc.create_user("ab", "password1").await.is_err());
        let err = svc.create_user("bob", "short").await.unwrap_err();
        assert_eq!(err.to_string(), "password must be at least 8 characters");
        let err = svc.create_user("bob", &"x".repeat(1025)).await.unwrap_err();
        assert_eq!(err.to_string(), "password must be at most 1024 characters");
    }

    #[tokio::test]
    async fn create_user_duplicate_is_a_client_error() {
        let svc = svc().await;
        svc.create_user("alice", "password1").await.unwrap();
        // username is normalized before the uniqueness check, so " Alice "
        // collides with "alice" — same as the Python (strip+lower first).
        let err = svc.create_user("Alice", "password2").await.unwrap_err();
        assert!(matches!(err, AuthError::Invalid(_)));
        assert_eq!(err.to_string(), "username already taken");
    }

    #[tokio::test]
    async fn get_list_patch_and_count_admins() {
        let svc = svc().await;
        let a = svc.create_user("alice", "password1").await.unwrap();
        svc.create_user("bob", "password1").await.unwrap();

        assert!(svc.get(&a.id).await.unwrap().is_some());
        assert!(svc.get("u-missing").await.unwrap().is_none());

        let listed = svc.list_users().await.unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|r| !r.disabled && r.role == "user"));

        // bad role is a client error
        assert!(svc.patch(&a.id, Some("root"), None).await.is_err());

        let patched = svc.patch(&a.id, Some("admin"), Some(true)).await.unwrap();
        assert!(patched.is_some());
        assert_eq!(patched.unwrap().role, "admin");
        assert_eq!(
            svc.count_admins().await.unwrap(),
            0,
            "disabled admin must not count"
        );
        let patched = svc.patch(&a.id, None, Some(false)).await.unwrap();
        assert!(!patched.unwrap().disabled);
        assert_eq!(svc.count_admins().await.unwrap(), 1);
        assert!(svc.get(&a.id).await.unwrap().unwrap().role == "admin");

        // no-op patch returns the row unchanged
        let noop = svc.patch(&a.id, None, None).await.unwrap();
        assert!(noop.is_some());
        assert_eq!(noop.unwrap().username, "alice");
    }
}

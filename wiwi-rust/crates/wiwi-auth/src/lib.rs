//! Port of `wiwi/auth` — virtual keys, budgets, user accounts, and batched
//! spend settlement.
//!
//! Layout mirrors the Python package one module at a time:
//! * [`keys`] — `auth/keys.py`: key generation + SHA-256-at-rest hashing
//! * [`users`] — `auth/users.py`: user CRUD, PBKDF2 passwords, signed cookies
//! * [`service`] — `auth/service.py`: `AuthService` — virtual keys, budgets,
//!   spend tracking, the reserve/reconcile/refund admission protocol
//! * [`spend_buffer`] — `auth/spend_buffer.py`: `SpendBuffer`
//!
//! ## SQLAlchemy → sqlx
//!
//! Python reaches the database through SQLAlchemy's dialect-neutral
//! `AsyncEngine` and branches on `engine.dialect.name == "postgresql"` in
//! three places (startup column introspection, `widen_pg_floats`, and the
//! bind-parameter syntax), so the port keeps both dialects behind the [`Db`]
//! enum instead of collapsing to `&SqlitePool`. Statements are written with
//! SQLAlchemy's `:name` parameters verbatim from the Python source and
//! translated at execution time (`?` for SQLite, `$N` for Postgres) exactly
//! the way SQLAlchemy compiles them per dialect.
//!
//! **Postgres parity:** every statement is shared verbatim between the two
//! arms; only parameter binding and the dialect-specific introspection
//! (`PRAGMA table_info` vs `information_schema.columns`) differ. Typed
//! `SqlVal` nulls exist specifically so `$N` NULL binds carry the column's
//! type on Postgres, where an untyped NULL is rejected. Postgres integers come
//! in three widths while SQLite stores all of them in 8 bytes, so the row
//! readers widen INT4/INT2 rather than demanding INT8 — see `pg_int` and
//! `tests/pg_int_widths.rs` (opt-in: `WIWI_TEST_PG_URL`).

mod keys;
mod service;
mod spend_buffer;
mod users;

pub use keys::{generate_virtual_key, hash_key, mask_key, PREFIX_VIRTUAL};
pub use service::{
    coerce_lane, coerce_limit, coerce_models, AuthInfo, AuthService, CreateKeyParams, KeyRecord,
    KeyType, OwnerKeyRecord, OWNER_FACING_FIELDS, UPDATABLE_FIELDS,
};
pub use spend_buffer::SpendBuffer;
pub use users::{
    hash_password, sign_session, verify_password, verify_session, UserInfo, UserRecord,
    UserService, PBKDF2_ITERS, SESSION_RENEW_AFTER_S, SESSION_TTL, USERS_DDL,
};

use sqlx::postgres::{PgPool, PgRow};
use sqlx::sqlite::{SqlitePool, SqliteRow};
use sqlx::Row;

/// Port of the Python auth package's exception surface.
///
/// Python raises `ValueError` for every caller-input problem (username/
/// password/limit validation, "username already taken", "custom key already
/// exists", the per-owner key cap) — the HTTP layer translates those into a
/// 400. `TypeError` is deliberately NOT represented: the Python module root
/// those out in favor of `ValueError` (AUDIT #80) so nothing escapes as a
/// 500, and the Rust type system makes the non-string cases unrepresentable.
/// Untranslated SQLAlchemy errors surface as 500s in Python; here they are
/// carried by the `Db` variant.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// `ValueError` — an input problem the caller translates into a client
    /// error (HTTP 400 in the Python app).
    #[error("{0}")]
    Invalid(String),
    /// An untranslated database error (HTTP 500 in the Python app).
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// A dialect-neutral database handle — the port of SQLAlchemy's `AsyncEngine`.
///
/// `Clone` is cheap: both underlying pools are internally reference-counted,
/// which is what lets a `UserService` and an `AuthService` share one engine
/// the way the Python app does (`users = UserService(svc.engine, ...)`).
#[derive(Debug, Clone)]
pub enum Db {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

/// A typed bind value, mirroring how SQLAlchemy binds per-dialect.
///
/// The three payloads exist so a NULL bind carries a type: Postgres rejects
/// an untyped/foreign-typed NULL on assignment (`column is of type X but
/// expression is of type Y` fires even for NULL), while SQLite is dynamically
/// typed and ignores it.
#[derive(Debug, Clone)]
pub enum SqlVal {
    /// TEXT column (TEXT / VARCHAR).
    Text(Option<String>),
    /// DOUBLE PRECISION / REAL column.
    Real(Option<f64>),
    /// INTEGER column.
    Int(Option<i64>),
}

impl SqlVal {
    pub fn text(s: impl Into<String>) -> Self {
        SqlVal::Text(Some(s.into()))
    }
    pub fn real(f: f64) -> Self {
        SqlVal::Real(Some(f))
    }
    pub fn int(i: i64) -> Self {
        SqlVal::Int(Some(i))
    }
}

/// A fetched row, dialect-neutral — the port of SQLAlchemy's positional
/// `row[i]` access.
pub enum DbRow {
    Sqlite(SqliteRow),
    Postgres(PgRow),
}

// sqlx rows are not Debug, so the derive cannot apply; hand-write it so
// DbRow still satisfies a Debug bound anywhere it is formatted.
impl std::fmt::Debug for DbRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbRow::Sqlite(_) => f.write_str("DbRow::Sqlite(..)"),
            DbRow::Postgres(_) => f.write_str("DbRow::Postgres(..)"),
        }
    }
}

impl DbRow {
    pub fn text(&self, i: usize) -> Result<String, sqlx::Error> {
        match self {
            DbRow::Sqlite(r) => r.try_get(i),
            DbRow::Postgres(r) => r.try_get(i),
        }
    }

    pub fn opt_text(&self, i: usize) -> Result<Option<String>, sqlx::Error> {
        match self {
            DbRow::Sqlite(r) => r.try_get(i),
            DbRow::Postgres(r) => r.try_get(i),
        }
    }

    pub fn real(&self, i: usize) -> Result<f64, sqlx::Error> {
        self.opt_real(i)?.ok_or_else(|| sqlx::Error::ColumnDecode {
            index: i.to_string(),
            source: "expected a numeric value".into(),
        })
    }

    /// Read a float column at either width.
    ///
    /// Postgres `REAL` is FLOAT4 and `DOUBLE PRECISION` is FLOAT8; sqlx will not
    /// hand FLOAT4 to `f64`. The Python widens `REAL` columns at startup
    /// (`widen_pg_floats`), but a column that predates that migration — or a
    /// database whose DDL ran outside this process — must still read.
    pub fn opt_real(&self, i: usize) -> Result<Option<f64>, sqlx::Error> {
        match self {
            DbRow::Sqlite(r) => r.try_get(i),
            DbRow::Postgres(r) => {
                if let Ok(v) = r.try_get::<Option<f64>, _>(i) {
                    return Ok(v); // FLOAT8
                }
                r.try_get::<Option<f32>, _>(i).map(|v| v.map(f64::from)) // FLOAT4
            }
        }
    }

    pub fn int(&self, i: usize) -> Result<i64, sqlx::Error> {
        self.opt_int(i)?.ok_or_else(|| sqlx::Error::ColumnDecode {
            index: i.to_string(),
            source: "expected an integer value".into(),
        })
    }

    /// Read an integer-boolean column (`0`/`1`, NULL = false).
    pub fn flag(&self, i: usize) -> Result<bool, sqlx::Error> {
        Ok(self.opt_int(i)?.unwrap_or(0) != 0)
    }

    /// Read an integer column whatever width the server reports.
    ///
    /// Postgres has three integer widths and these schemas use the smaller
    /// ones: the DDL (and SQLAlchemy's `Integer` before it) declares
    /// `SERIAL`/`INTEGER`, which are INT4, while `i64` is INT8. sqlx refuses
    /// that combination outright — `mismatched types; Rust type Option<i64>
    /// (as SQL type INT8) is not compatible with SQL type INT4` — so ask for
    /// each width in turn and widen. SQLite stores every integer in 8 bytes,
    /// so it only ever needs the `i64` arm.
    pub fn opt_int(&self, i: usize) -> Result<Option<i64>, sqlx::Error> {
        match self {
            DbRow::Sqlite(r) => r.try_get(i),
            DbRow::Postgres(r) => pg_int(r, i),
        }
    }

    /// Read a numeric column as `f64` whatever storage class it landed in.
    ///
    /// The Python reads `rpm` out of an INTEGER column with SQLite's dynamic
    /// typing, so a non-integral value written before the whole-number rule
    /// (`create_key` historically accepted `rpm=2.5`) is REAL at rest and
    /// still readable. This getter keeps that tolerance, and covers the same
    /// INT4/INT8 split that [`Self::opt_int`] documents.
    pub fn opt_num(&self, i: usize) -> Result<Option<f64>, sqlx::Error> {
        match self.opt_int(i) {
            Ok(Some(v)) => Ok(Some(v as f64)),
            // NULL in an integer column: the float arm would report a type
            // mismatch for that NULL (`expected FLOAT8, found INT4`), which
            // says nothing useful about the row.
            Ok(None) => Ok(None),
            Err(int_err) => match self.opt_real(i) {
                Ok(v) => Ok(v),
                Err(_) => Err(int_err),
            },
        }
    }
}

/// Decode a Postgres integer column at every width the server can report.
///
/// `i64` first because it is the widest and the only one SQLite uses; then
/// INT4 (`SERIAL`/`INTEGER`) and INT2 (`SMALLINT`). A NULL answers `Some(None)`
/// at whichever width matches, so a nullable INT4 column reads as `None`
/// rather than a type error.
fn pg_int(r: &PgRow, i: usize) -> Result<Option<i64>, sqlx::Error> {
    if let Ok(v) = r.try_get::<Option<i64>, _>(i) {
        return Ok(v);
    }
    if let Ok(v) = r.try_get::<Option<i32>, _>(i) {
        return Ok(v.map(i64::from));
    }
    if let Ok(v) = r.try_get::<Option<i16>, _>(i) {
        return Ok(v.map(i64::from));
    }
    // Nothing matched: report the column's real type, not the one we asked for.
    Err(sqlx::Error::ColumnDecode {
        index: i.to_string(),
        source: format!("expected an integer, found SQL type {}", pg_type_name(r, i)).into(),
    })
}

/// The server's own name for column `i` (`INT4`, `TEXT`, …) for error text.
fn pg_type_name(r: &PgRow, i: usize) -> String {
    use sqlx::{TypeInfo, ValueRef};
    r.try_get_raw(i)
        .map(|v| v.type_info().name().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Translate SQLAlchemy-style `:name` parameters into the dialect's bind
/// syntax: `?` positional for SQLite, `$N` for Postgres.
///
/// For SQLite every occurrence becomes its own `?` (bound once per
/// occurrence); for Postgres a repeated name reuses the same `$N` (bound once
/// per unique name, first-appearance order) — the same compilation SQLAlchemy
/// performs per dialect. None of the ported SQL contains `::` casts or colons
/// inside string literals.
fn translate_named(sql: &str, pg: bool) -> (String, Vec<String>) {
    let mut out = String::with_capacity(sql.len());
    let mut names: Vec<String> = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > i + 1 {
                let name = &sql[i + 1..j];
                if pg {
                    let n = match names.iter().position(|n| n == name) {
                        Some(p) => p + 1,
                        None => {
                            names.push(name.to_string());
                            names.len()
                        }
                    };
                    out.push_str(&format!("${n}"));
                } else {
                    out.push('?');
                    names.push(name.to_string());
                }
                i = j;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    (out, names)
}

fn lookup_param<'a>(params: &'a [(&'a str, SqlVal)], name: &str) -> &'a SqlVal {
    &params
        .iter()
        .find(|(k, _)| *k == name)
        .unwrap_or_else(|| panic!("unbound query parameter :{name}"))
        .1
}

macro_rules! bind_named {
    ($query:expr, $names:expr, $params:expr) => {{
        let mut q = $query;
        for name in &$names {
            q = match lookup_param($params, name) {
                SqlVal::Text(s) => q.bind(s.clone()),
                SqlVal::Real(f) => q.bind(*f),
                SqlVal::Int(i) => q.bind(*i),
            };
        }
        q
    }};
}

impl Db {
    pub fn sqlite(pool: SqlitePool) -> Self {
        Db::Sqlite(pool)
    }

    pub fn postgres(pool: PgPool) -> Self {
        Db::Postgres(pool)
    }

    /// `engine.dialect.name == "postgresql"` — the branch the Python takes
    /// for introspection and Postgres-only migrations.
    pub fn is_pg(&self) -> bool {
        matches!(self, Db::Postgres(_))
    }

    /// Execute a statement, returning rows affected (SQLAlchemy's
    /// `result.rowcount`).
    pub async fn execute(&self, sql: &str, params: &[(&str, SqlVal)]) -> Result<u64, sqlx::Error> {
        match self {
            Db::Sqlite(pool) => {
                let (sql, names) = translate_named(sql, false);
                let q = bind_named!(sqlx::query::<sqlx::Sqlite>(&sql), names, params);
                Ok(q.execute(pool).await?.rows_affected())
            }
            Db::Postgres(pool) => {
                let (sql, names) = translate_named(sql, true);
                let q = bind_named!(sqlx::query::<sqlx::Postgres>(&sql), names, params);
                Ok(q.execute(pool).await?.rows_affected())
            }
        }
    }

    /// First row or None (SQLAlchemy `.first()`).
    pub async fn fetch_optional(
        &self,
        sql: &str,
        params: &[(&str, SqlVal)],
    ) -> Result<Option<DbRow>, sqlx::Error> {
        match self {
            Db::Sqlite(pool) => {
                let (sql, names) = translate_named(sql, false);
                let q = bind_named!(sqlx::query::<sqlx::Sqlite>(&sql), names, params);
                Ok(q.fetch_optional(pool).await?.map(DbRow::Sqlite))
            }
            Db::Postgres(pool) => {
                let (sql, names) = translate_named(sql, true);
                let q = bind_named!(sqlx::query::<sqlx::Postgres>(&sql), names, params);
                Ok(q.fetch_optional(pool).await?.map(DbRow::Postgres))
            }
        }
    }

    /// All rows (SQLAlchemy `.all()`).
    pub async fn fetch_all(
        &self,
        sql: &str,
        params: &[(&str, SqlVal)],
    ) -> Result<Vec<DbRow>, sqlx::Error> {
        match self {
            Db::Sqlite(pool) => {
                let (sql, names) = translate_named(sql, false);
                let q = bind_named!(sqlx::query::<sqlx::Sqlite>(&sql), names, params);
                Ok(q.fetch_all(pool)
                    .await?
                    .into_iter()
                    .map(DbRow::Sqlite)
                    .collect())
            }
            Db::Postgres(pool) => {
                let (sql, names) = translate_named(sql, true);
                let q = bind_named!(sqlx::query::<sqlx::Postgres>(&sql), names, params);
                Ok(q.fetch_all(pool)
                    .await?
                    .into_iter()
                    .map(DbRow::Postgres)
                    .collect())
            }
        }
    }

    /// Open a multi-statement transaction (`engine.begin()` in Python).
    /// Uncommitted transactions roll back automatically on drop.
    pub async fn begin(&self) -> Result<DbTransaction, sqlx::Error> {
        match self {
            Db::Sqlite(pool) => Ok(DbTransaction::Sqlite(pool.begin().await?)),
            Db::Postgres(pool) => Ok(DbTransaction::Postgres(pool.begin().await?)),
        }
    }
}

/// A transaction handle over the same named-parameter SQL dialect as [`Db`].
pub enum DbTransaction {
    Sqlite(sqlx::Transaction<'static, sqlx::Sqlite>),
    Postgres(sqlx::Transaction<'static, sqlx::Postgres>),
}

impl DbTransaction {
    pub fn is_pg(&self) -> bool {
        matches!(self, DbTransaction::Postgres(_))
    }

    pub async fn execute(
        &mut self,
        sql: &str,
        params: &[(&str, SqlVal)],
    ) -> Result<u64, sqlx::Error> {
        match self {
            DbTransaction::Sqlite(tx) => {
                let (sql, names) = translate_named(sql, false);
                let q = bind_named!(sqlx::query::<sqlx::Sqlite>(&sql), names, params);
                Ok(q.execute(&mut **tx).await?.rows_affected())
            }
            DbTransaction::Postgres(tx) => {
                let (sql, names) = translate_named(sql, true);
                let q = bind_named!(sqlx::query::<sqlx::Postgres>(&sql), names, params);
                Ok(q.execute(&mut **tx).await?.rows_affected())
            }
        }
    }

    pub async fn fetch_optional(
        &mut self,
        sql: &str,
        params: &[(&str, SqlVal)],
    ) -> Result<Option<DbRow>, sqlx::Error> {
        match self {
            DbTransaction::Sqlite(tx) => {
                let (sql, names) = translate_named(sql, false);
                let q = bind_named!(sqlx::query::<sqlx::Sqlite>(&sql), names, params);
                Ok(q.fetch_optional(&mut **tx).await?.map(DbRow::Sqlite))
            }
            DbTransaction::Postgres(tx) => {
                let (sql, names) = translate_named(sql, true);
                let q = bind_named!(sqlx::query::<sqlx::Postgres>(&sql), names, params);
                Ok(q.fetch_optional(&mut **tx).await?.map(DbRow::Postgres))
            }
        }
    }

    pub async fn fetch_all(
        &mut self,
        sql: &str,
        params: &[(&str, SqlVal)],
    ) -> Result<Vec<DbRow>, sqlx::Error> {
        match self {
            DbTransaction::Sqlite(tx) => {
                let (sql, names) = translate_named(sql, false);
                let q = bind_named!(sqlx::query::<sqlx::Sqlite>(&sql), names, params);
                Ok(q.fetch_all(&mut **tx)
                    .await?
                    .into_iter()
                    .map(DbRow::Sqlite)
                    .collect())
            }
            DbTransaction::Postgres(tx) => {
                let (sql, names) = translate_named(sql, true);
                let q = bind_named!(sqlx::query::<sqlx::Postgres>(&sql), names, params);
                Ok(q.fetch_all(&mut **tx)
                    .await?
                    .into_iter()
                    .map(DbRow::Postgres)
                    .collect())
            }
        }
    }

    pub async fn commit(self) -> Result<(), sqlx::Error> {
        match self {
            DbTransaction::Sqlite(tx) => tx.commit().await,
            DbTransaction::Postgres(tx) => tx.commit().await,
        }
    }

    pub async fn rollback(self) -> Result<(), sqlx::Error> {
        match self {
            DbTransaction::Sqlite(tx) => tx.rollback().await,
            DbTransaction::Postgres(tx) => tx.rollback().await,
        }
    }
}

/// `sqlalchemy.exc.IntegrityError` on a UNIQUE constraint — the condition the
/// Python catches and re-raises as `ValueError`.
pub(crate) fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .map(|d| d.is_unique_violation())
        .unwrap_or(false)
}

/// Wall-clock epoch seconds — the Python stores `time.time()` floats in
/// `created_at`/`updated_at`/`expires_at` columns.
pub(crate) fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Lowercase hex encoding (`bytes.hex()` in Python; hand-rolled to avoid a
/// dependency — the sha256-hexdigest and PBKDF2 salt formats need it).
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// `bytes.fromhex()` — None on malformed input, mirroring the ValueError the
/// Python catches in `verify_password`. Python skips ASCII whitespace
/// (`0x09..=0x0d` and space) *between* byte pairs, never inside a pair and
/// never non-ASCII whitespace.
pub(crate) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i < b.len() {
        if matches!(b[i], b' ' | 0x09..=0x0d) {
            i += 1;
            continue;
        }
        if i + 1 >= b.len() {
            return None;
        }
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

/// Python `str.strip()` — Unicode White_Space plus U+001C..=U+001F, which
/// Python's `str.isspace()` (and therefore `strip()`) treats as whitespace
/// while Rust's `char::is_whitespace` does not.
pub(crate) fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

/// `hmac.compare_digest` — constant-time equality.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_params_translate_positional_for_sqlite() {
        let (sql, names) = translate_named(
            "UPDATE vkeys SET spend_to_date = spend_to_date + :c WHERE id = :id AND a <= :c",
            false,
        );
        assert_eq!(
            sql,
            "UPDATE vkeys SET spend_to_date = spend_to_date + ? WHERE id = ? AND a <= ?"
        );
        assert_eq!(names, ["c", "id", "c"]);
    }

    #[test]
    fn named_params_translate_numbered_for_postgres() {
        let (sql, names) = translate_named(
            "UPDATE vkeys SET spend_to_date = spend_to_date + :c WHERE id = :id AND a <= :c",
            true,
        );
        assert_eq!(
            sql,
            "UPDATE vkeys SET spend_to_date = spend_to_date + $1 WHERE id = $2 AND a <= $1"
        );
        assert_eq!(names, ["c", "id"]);
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(hex_encode(&[0x00, 0xff, 0x10]), "00ff10");
        assert_eq!(hex_decode("00ff10").unwrap(), vec![0x00, 0xff, 0x10]);
        assert!(hex_decode("0").is_none());
        assert!(hex_decode("zz").is_none());
        // Python `bytes.fromhex` skips ASCII whitespace between pairs only
        assert_eq!(hex_decode(" ab  cd\n").unwrap(), vec![0xab, 0xcd]);
        assert_eq!(hex_decode("ab\x0bcd").unwrap(), vec![0xab, 0xcd]);
        assert!(hex_decode("a bc").is_none(), "no space inside a byte pair");
        assert!(
            hex_decode("ab\u{00a0}cd").is_none(),
            "no NBSP in bytes.fromhex"
        );
        assert!(hex_decode("ab ").is_some());
        assert!(hex_decode("a b").is_none());
    }

    #[test]
    fn py_strip_matches_python_strip() {
        assert_eq!(py_strip("\x1c\x1f\u{00a0} Alice \u{3000}\x1d"), "Alice");
    }

    #[test]
    fn ct_eq_compares_content_not_timing_shape() {
        assert!(ct_eq(b"same", b"same"));
        assert!(!ct_eq(b"same", b"samf"));
        assert!(!ct_eq(b"same", b"different"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"", b"a"));
        assert!(!ct_eq(b"a", b""));
        assert!(!ct_eq(&[0x00, 0xff], &[0x00, 0xfe]));
    }
}

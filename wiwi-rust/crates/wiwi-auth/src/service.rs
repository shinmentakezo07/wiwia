//! Port of `wiwi/auth/service.py` — master + virtual keys, in-memory cache,
//! budget/rpm/tpm state.
//!
//! Storage is SQLite or PostgreSQL via the [`Db`] dialect enum; keys are
//! stored hashed, plaintext shown once at creation. Cache TTL 60s; admin
//! mutations evict actively.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::keys::{generate_virtual_key, hash_key};
use crate::spend_buffer::SpendBuffer;
use crate::users::USERS_DDL;
use crate::{ct_eq, epoch_now, hex_encode, is_unique_violation, AuthError, Db, DbRow, SqlVal};

// Scalar key limits where 0 must be REJECTED rather than stored. Kept as one
// named set so the rule cannot drift between the create and update paths, and
// so the fields that legitimately accept 0 stay visibly outside it.
fn zero_is_not_a_cap(name: &str) -> bool {
    matches!(name, "rpm" | "tpm" | "ttl_seconds")
}

/// Port of `_coerce_limit` — validate a numeric key limit (input arrives as
/// JSON, hence `serde_json::Value`).
///
/// Rejects negatives and non-numeric input up front. A stored negative
/// rpm/tpm made the rate limiter read an empty window and raise IndexError,
/// returning HTTP 500 for every request on that key — and a negative budget
/// would let spend run backwards. Names in [`zero_is_not_a_cap`] also reject
/// 0, because every consumer treats a falsy limit as "no limit at all".
pub fn coerce_limit(value: Option<&Value>, name: &str) -> Result<Option<f64>, AuthError> {
    let Some(value) = value else { return Ok(None) };
    if value.is_null() {
        return Ok(None);
    }
    let num = match value {
        // ValueError (not TypeError) on purpose: every caller translates
        // ValueError into a 400 for the client, and these are input problems.
        Value::Bool(_) => {
            return Err(AuthError::Invalid(format!(
                "{name} must be a number, not a boolean"
            )))
        }
        Value::Number(n) => n.as_f64(),
        Value::String(s) => parse_py_float(s),
        _ => None,
    }
    .ok_or_else(|| AuthError::Invalid(format!("{name} must be a number")))?;
    if num.is_nan() || num.is_infinite() {
        return Err(AuthError::Invalid(format!(
            "{name} must be a finite number"
        )));
    }
    if num < 0.0 {
        return Err(AuthError::Invalid(format!("{name} must be >= 0")));
    }
    if num == 0.0 && zero_is_not_a_cap(name) {
        // A zero scalar cap on a virtual key is not a cap, it is a *skipped*
        // cap: the rate limiter guards each scope with a truthy test, so a
        // stored 0 means "unlimited" — the opposite of what an operator
        // parking a key by setting it to zero intends (AUDIT #163).
        // ``ttl_seconds`` joins for the same shape of ambiguity: 0 is falsy
        // on create (no expiry) and non-null on update (expire now), so no
        // single meaning is safe (AUDIT #202). ``max_budget`` is
        // deliberately NOT here — a budget of 0 is a meaningful "spend
        // nothing" cap that the limiter's budget check reads with ``is not
        // None``, and ``expires_at`` is an absolute epoch where 0 already
        // means "long expired".
        return Err(AuthError::Invalid(format!("{name} must be > 0")));
    }
    Ok(Some(num))
}

/// Python `float(str)` for string inputs to `_coerce_limit`: strips Unicode
/// whitespace and allows single `_` separators strictly between ASCII digits
/// (`"1_0"` → 10.0). Python's `float()` also accepts `nan`/`inf`/`infinity`
/// spellings, which `parse` handles; the caller's finite check then rejects
/// them with `"<name> must be a finite number"`.
pub(crate) fn parse_py_float(s: &str) -> Option<f64> {
    let t = crate::py_strip(s);
    if t.is_empty() {
        return None;
    }
    if t.contains('_') {
        let bytes = t.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'_'
                && (i == 0
                    || !bytes[i - 1].is_ascii_digit()
                    || !bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
            {
                return None;
            }
        }
        let cleaned: String = t.chars().filter(|c| *c != '_').collect();
        cleaned.parse::<f64>().ok()
    } else {
        t.parse::<f64>().ok()
    }
}

/// Port of `_coerce_lane` — validate a virtual key's concurrency-lane name.
///
/// ``priority`` is the one [`UPDATABLE_FIELDS`] entry that is not a limit: it
/// names a lane in ``RouterSettings.priority_lanes`` and therefore needs
/// string validation rather than [`coerce_limit`]'s numeric one — the
/// mismatch is what made ``PATCH /admin/keys/{id}`` answer 400 for every
/// priority value.
///
/// A number is rejected rather than coerced (a lane named ``"2.0"`` matches
/// nothing and silently degrades to ``default_lane``); an empty or
/// whitespace-only name likewise. Null clears the lane.
pub fn coerce_lane(value: Option<&Value>) -> Result<Option<String>, AuthError> {
    let Some(value) = value else { return Ok(None) };
    if value.is_null() {
        return Ok(None);
    }
    let Value::String(s) = value else {
        return Err(AuthError::Invalid(
            "priority must be a lane name string".to_string(),
        ));
    };
    let name = crate::py_strip(s);
    if name.is_empty() {
        return Err(AuthError::Invalid(
            "priority must be a non-empty lane name".to_string(),
        ));
    }
    Ok(Some(name.to_string()))
}

/// Port of `_coerce_models` — normalize the models allowlist.
///
/// A bare string was being iterated into per-character entries, so
/// ``models: "abc"`` silently became ``["a", "b", "c"]``. Null/absent means
/// "no restriction" and normalizes to the empty list (the Python stored
/// ``models or []``).
pub fn coerce_models(value: Option<&Value>) -> Result<Vec<String>, AuthError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    match value {
        Value::String(s) => Ok(vec![s.clone()]),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Value::String(s) = item else {
                    // ValueError: callers map it to a 400 for the client.
                    return Err(AuthError::Invalid(
                        "models must be a list of strings".to_string(),
                    ));
                };
                out.push(s.clone());
            }
            Ok(out)
        }
        _ => Err(AuthError::Invalid(
            "models must be a list of strings".to_string(),
        )),
    }
}

/// Port of the closed ``key_type: str  # "master" | "virtual"`` field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyType {
    #[default]
    Virtual,
    Master,
}

impl KeyType {
    pub fn as_str(&self) -> &'static str {
        match self {
            KeyType::Master => "master",
            KeyType::Virtual => "virtual",
        }
    }
}

/// Port of `AuthInfo`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AuthInfo {
    pub key_id: String,
    pub key_type: KeyType,
    #[serde(default)]
    pub alias: String,
    /// Empty = all allowed.
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub max_budget: Option<f64>,
    #[serde(default)]
    pub spend_to_date: f64,
    /// Dollars already committed by admitted-but-unbilled in-flight requests
    /// (AUDIT #324). The admission gate must count them, or N concurrent
    /// requests can each pass a cap that only covers one; spend reporting
    /// must not, or operators would see money that was never billed.
    #[serde(default)]
    pub budget_reserved: f64,
    #[serde(default)]
    pub rpm: Option<i64>,
    #[serde(default)]
    pub tpm: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<f64>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub owner_id: Option<String>,
    /// Lane name for router concurrency lanes (RouterSettings.priority_lanes).
    /// None means "no lane declared", which the router reads as
    /// ``default_lane``. Never a capacity grant: a lane only bounds what this
    /// key may hold, so an unset lane is the safer of the two defaults.
    #[serde(default)]
    pub priority: Option<String>,
}

impl AuthInfo {
    /// Port of the ``over_budget`` property.
    ///
    /// ``budget_reserved`` is part of the committed total: a reservation is
    /// money this key owes the moment its in-flight requests come back
    /// (AUDIT #324). Reading plain ``spend_to_date`` here is exactly the
    /// post-hoc shape that let overspend scale with concurrency.
    pub fn over_budget(&self) -> bool {
        self.max_budget
            .map(|m| self.spend_to_date + self.budget_reserved >= m)
            .unwrap_or(false)
    }
}

/// Port of `CREATE_SQL` — the vkeys table.
pub const CREATE_SQL: &str = "
CREATE TABLE IF NOT EXISTS vkeys (
  id TEXT PRIMARY KEY,
  key_hash TEXT UNIQUE NOT NULL,
  key_alias TEXT NOT NULL DEFAULT '',
  models TEXT NOT NULL DEFAULT '[]',
  max_budget DOUBLE PRECISION,
  spend_to_date DOUBLE PRECISION NOT NULL DEFAULT 0,
  budget_reserved DOUBLE PRECISION NOT NULL DEFAULT 0,
  reserved_at DOUBLE PRECISION NOT NULL DEFAULT 0,
  reservation_owner TEXT,
  rpm INTEGER,
  tpm INTEGER,
  expires_at DOUBLE PRECISION,
  disabled INTEGER NOT NULL DEFAULT 0,
  owner_id TEXT,
  priority TEXT,
  created_at DOUBLE PRECISION NOT NULL,
  updated_at DOUBLE PRECISION NOT NULL
);
";

/// Port of the admin projection dict returned by `list_keys`/`get_key` —
/// the exact JSON keys the Python dict carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyRecord {
    pub id: String,
    pub alias: String,
    pub models: Vec<String>,
    pub max_budget: Option<f64>,
    pub spend_to_date: f64,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub expires_at: Option<f64>,
    pub disabled: bool,
    pub owner_id: Option<String>,
    pub budget_reserved: f64,
    pub priority: Option<String>,
}

/// The tenant-facing projection of `list_keys_for_owner` — same shape as
/// [`KeyRecord`] minus `owner_id` (the WHERE clause has already fixed it).
/// Keeping the two in step is deliberate: they used to diverge, and
/// priority/budget_reserved were visible to admins but invisible to the
/// tenant the same row describes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnerKeyRecord {
    pub id: String,
    pub alias: String,
    pub models: Vec<String>,
    pub max_budget: Option<f64>,
    pub spend_to_date: f64,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub expires_at: Option<f64>,
    pub disabled: bool,
    pub budget_reserved: f64,
    pub priority: Option<String>,
}

/// Port of `AuthService.UPDATABLE_FIELDS`.
pub const UPDATABLE_FIELDS: &[&str] = &[
    "max_budget",
    "rpm",
    "tpm",
    "models",
    "expires_at",
    "ttl_seconds",
    "priority",
];

/// Port of `OWNER_FACING_FIELDS` — the subset of [`UPDATABLE_FIELDS`] a key's
/// *owner* may change on their own key. Every other field is an operator
/// control: ``max_budget``, ``rpm``, ``tpm`` and ``models`` are exactly how
/// an operator caps a tenant, so letting the tenant clear them defeats the
/// cap (AUDIT #220). ``expires_at``/``ttl_seconds`` are excluded for the same
/// reason — an owner extending their own expiry defeats a time-boxed grant.
/// ``priority`` is excluded likewise: a lane is how an operator keeps one
/// tenant's bulk traffic off another's interactive path.
pub const OWNER_FACING_FIELDS: &[&str] = &[];

/// Port of `secrets_hex` — `secrets.token_hex(8)`.
pub fn secrets_hex() -> String {
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    hex_encode(&b)
}

/// Port of `AuthService.create_key`'s parameter list. The five limit-ish
/// fields stay `serde_json::Value`-typed (Python's `object`) because their
/// validation — bool rejection, string coercion, whole-number checks — is
/// deliberately owned by this module, exactly as in Python.
#[derive(Debug, Clone, Default)]
pub struct CreateKeyParams {
    pub alias: String,
    pub models: Option<Value>,
    pub max_budget: Option<Value>,
    pub rpm: Option<Value>,
    pub tpm: Option<Value>,
    pub ttl_seconds: Option<Value>,
    pub custom_key: Option<String>,
    pub owner_id: Option<String>,
    pub priority: Option<Value>,
}

/// One cache entry: (auth info or negative marker, monotonic timestamp,
/// write-order tag for FIFO eviction).
type CacheEntry = (Option<AuthInfo>, f64, u64);

/// Port of `AuthService`.
///
/// ## Python lock semantics → Rust
/// * the lookup cache and the eviction-generation counter are Python plain
///   attributes touched synchronously between awaits → a `std::sync::Mutex`
///   map plus an `AtomicU64` (never held across an await);
/// * the per-owner create lock is an `asyncio.Lock` held across the
///   count→insert awaits → `tokio::sync::Mutex`, one per owner id, mirroring
///   the weak-valued dict (entries are dropped once nobody holds them).
pub struct AuthService {
    pub(crate) db: Db,
    master_hash: String,
    /// Shared-database mode: another live process may hold reservations in
    /// this same table, so startup must not zero them. Single-process mode
    /// keeps the original immediate reclaim (a crash leaves nothing live).
    shared_database: bool,
    reservation_stale_s: f64,
    boot_id: String,
    ttl: f64,
    /// Bumped by every cache eviction. `authenticate()` compares the value
    /// it read before its DB lookup against the current one, so a revocation
    /// landing mid-lookup cannot be undone by the late store (AUDIT #162).
    evict_gen: AtomicU64,
    is_pg: bool,
    /// Set by ``AppState`` when spend batching is enabled. Admin reads flush
    /// it first so an operator never sees a stale ``spend_to_date``. Typed as
    /// a concrete Arc (no import cycle: both types live in this crate).
    /// This forms a deliberate reference cycle with `SpendBuffer::auth`,
    /// mirroring the Python module's mutual references; both objects live
    /// for the process lifetime.
    spend_buffer: Mutex<Option<Arc<SpendBuffer>>>,
    /// Ceiling on live keys per owner. The only un-owned keys are the
    /// synthetic master's (it has no ``users`` row); those stay exempt and
    /// the check below only fires for a real owner.
    max_keys_per_user: usize,
    /// Per owner, not global: two users creating keys concurrently must not
    /// serialize. Entries whose lock is held by nobody are dropped on the
    /// next acquire — the port of the Python weak-value dictionary, so an
    /// unbounded stream of owner ids cannot grow the map.
    owner_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Hard ceiling on cached lookups. Entries are removed on create/delete/
    /// update, but a scan of nonexistent keys inserts negative entries that
    /// nothing ever removes, so the read path also bounds it.
    max_cache_entries: usize,
    cache: Mutex<HashMap<String, CacheEntry>>,
    next_order: AtomicU64,
    mono_epoch: Instant,
}

impl AuthService {
    /// Python defaults: `max_keys_per_user=50`, `shared_database=False`,
    /// `reservation_stale_s=600.0`.
    pub fn with_defaults(db: Db, master_key_plaintext: &str) -> Self {
        Self::new(db, master_key_plaintext, 50, false, 600.0)
    }

    pub fn new(
        db: Db,
        master_key_plaintext: &str,
        max_keys_per_user: usize,
        shared_database: bool,
        reservation_stale_s: f64,
    ) -> Self {
        AuthService {
            is_pg: db.is_pg(),
            master_hash: hash_key(master_key_plaintext),
            shared_database,
            reservation_stale_s: reservation_stale_s.max(1.0),
            boot_id: uuid::Uuid::new_v4().simple().to_string(),
            ttl: 60.0,
            evict_gen: AtomicU64::new(0),
            spend_buffer: Mutex::new(None),
            max_keys_per_user,
            owner_locks: Mutex::new(HashMap::new()),
            max_cache_entries: 10_000,
            cache: Mutex::new(HashMap::new()),
            next_order: AtomicU64::new(0),
            mono_epoch: Instant::now(),
            db,
        }
    }

    /// The engine, for callers that share it (tests construct a
    /// `UserService` over the same engine, mirroring the Python).
    /// The SHA-256 hex digest of the configured master key.
    ///
    /// Exposed read-only so the backup restore can refuse a `vkeys` row whose
    /// `key_hash` equals the master credential — the master lives in config,
    /// not the table, and must not be smuggled in through a restore
    /// (`wiwi/server/backup.py`'s `master_hash` check).
    pub fn master_hash(&self) -> &str {
        &self.master_hash
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    fn mono_now(&self) -> f64 {
        self.mono_epoch.elapsed().as_secs_f64()
    }

    /// Port of `_sweep_cache` — drop expired entries; if still over the cap,
    /// drop the oldest-written half. Called on cache insertions, so the map
    /// stays bounded no matter how many distinct (possibly bogus) keys are
    /// presented. (Python evicts the front half of an insertion-ordered
    /// dict; the `order` tag carries that recency here.)
    fn sweep_locked(&self, cache: &mut HashMap<String, CacheEntry>, now: f64) {
        if cache.len() < self.max_cache_entries {
            return;
        }
        cache.retain(|_, (_, ts, _)| now - *ts < self.ttl);
        if cache.len() < self.max_cache_entries {
            return;
        }
        // Still full: everything is fresh, so evict by write age — the
        // oldest `len // 2` entries, matching Python's
        // `list(self._cache)[:len(self._cache) // 2]`.
        let mut orders: Vec<u64> = cache.values().map(|(_, _, o)| *o).collect();
        orders.sort_unstable();
        let cutoff = orders[orders.len() / 2];
        cache.retain(|_, (_, _, o)| *o >= cutoff);
    }

    /// Port of `startup` — DDL + additive migrations + reservation reconcile.
    pub async fn startup(&self) -> Result<(), AuthError> {
        // `_lookup_db` joins `users` to enforce owner revocation (AUDIT #148),
        // so the table must exist even when `UserService.startup` has not
        // run — standalone AuthService uses (tests, tools) and any startup
        // ordering. Reuses UserService's own DDL constant so the two can
        // never drift into different shapes.
        self.db.execute(USERS_DDL, &[]).await?;
        self.db.execute(CREATE_SQL, &[]).await?;
        // Index for ORDER BY created_at DESC in list_keys()
        self.db
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_vkeys_created_at ON vkeys(created_at DESC)",
                &[],
            )
            .await?;
        // Additive migrations (idempotent): introspect existing columns.
        let cols: HashSet<String> = if self.is_pg {
            let rows = self
                .db
                .fetch_all(
                    "SELECT column_name FROM information_schema.columns\
                     \x20WHERE table_schema = current_schema() AND table_name = 'vkeys'",
                    &[],
                )
                .await?;
            let mut out = HashSet::new();
            for r in rows {
                out.insert(r.text(0)?);
            }
            out
        } else {
            let rows = self.db.fetch_all("PRAGMA table_info(vkeys)", &[]).await?;
            let mut out = HashSet::new();
            for r in rows {
                out.insert(r.text(1)?);
            }
            out
        };
        // owner_id column + index (AUDIT #148); budget_reserved — existing
        // databases get the column at 0, which preserves their previous
        // semantics exactly (AUDIT #324); priority is nullable so existing
        // keys read as "no lane" and land on default_lane — never a silent
        // capacity upgrade; reserved_at/reservation_owner let a
        // shared-database startup reclaim only genuinely dead reservations
        // instead of a live sibling's.
        if !cols.contains("owner_id") {
            self.db
                .execute("ALTER TABLE vkeys ADD COLUMN owner_id TEXT", &[])
                .await?;
        }
        if !cols.contains("budget_reserved") {
            self.db
                .execute(
                    "ALTER TABLE vkeys ADD COLUMN budget_reserved DOUBLE PRECISION NOT NULL DEFAULT 0",
                    &[],
                )
                .await?;
        }
        if !cols.contains("priority") {
            self.db
                .execute("ALTER TABLE vkeys ADD COLUMN priority TEXT", &[])
                .await?;
        }
        if !cols.contains("reserved_at") {
            self.db
                .execute(
                    "ALTER TABLE vkeys ADD COLUMN reserved_at DOUBLE PRECISION NOT NULL DEFAULT 0",
                    &[],
                )
                .await?;
        }
        if !cols.contains("reservation_owner") {
            self.db
                .execute("ALTER TABLE vkeys ADD COLUMN reservation_owner TEXT", &[])
                .await?;
        }
        if self.is_pg {
            // Postgres-only: databases created before CREATE_SQL said
            // DOUBLE PRECISION store these as 4-byte REAL, which floors
            // spend accumulation and collapses rapid created_at values
            // (round 108).
            self.db
                .widen_pg_floats(
                    "vkeys",
                    &[
                        "max_budget",
                        "spend_to_date",
                        "budget_reserved",
                        "expires_at",
                        "created_at",
                        "updated_at",
                    ],
                )
                .await?;
        }
        self.db
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_vkeys_owner ON vkeys(owner_id)",
                &[],
            )
            .await?;
        // Reconcile in-flight budget reservations (AUDIT #391).
        //
        // Every *in-process* exit releases a reservation — the success
        // settle, the non-success tail and the streaming teardown all funnel
        // through `release_budget_reservation`. The one exit none of them can
        // cover is a hard crash: SIGKILL, OOM, container restart. All three
        // are skipped, and nothing cleared the column afterwards, so a
        // stranded reservation survived the restart and the key was refused
        // with 402 ``budget_exhausted`` on every subsequent request having
        // actually spent $0.00 — with no admin route able to clear it.
        //
        // Zeroing is sound because a reservation is admission-scoped by
        // definition; no live process can depend on a value written before
        // the current one booted, and a running process holds its own
        // reservations in memory where this cannot reach them. It also cannot
        // lose real spend: ``spend_to_date`` is a separate column that only
        // ``update_spend`` writes. Idempotent, so a second startup is a
        // no-op.
        //
        // Shared-database mode (several gateway processes on one DB): a
        // blanket reset also erases a LIVE sibling's in-flight reservations,
        // which inflates its headroom and re-opens the overspend window
        // AUDIT #324 closed. There, only rows whose ``reserved_at`` is
        // missing (legacy) or older than the stale horizon are reclaimed —
        // conservative, never an overspend.
        if self.shared_database {
            self.db
                .execute(
                    "UPDATE vkeys SET budget_reserved = 0, reserved_at = 0, reservation_owner = NULL\
                     \x20WHERE budget_reserved > 0 AND (reserved_at = 0 OR reserved_at < :cutoff)",
                    &[("cutoff", SqlVal::real(epoch_now() - self.reservation_stale_s))],
                )
                .await?;
        } else {
            self.db
                .execute(
                    "UPDATE vkeys SET budget_reserved = 0, reserved_at = 0, reservation_owner = NULL",
                    &[],
                )
                .await?;
        }
        Ok(())
    }

    /// True when the info carries an expiry that has already passed. Wall
    /// clock, matching how ``expires_at`` is written and compared.
    fn expired(info: &AuthInfo) -> bool {
        info.expires_at.map(|e| epoch_now() > e).unwrap_or(false)
    }

    /// Port of `authenticate` — None for an unknown/revoked/expired key.
    pub async fn authenticate(&self, plaintext: &str) -> Result<Option<AuthInfo>, AuthError> {
        let h = hash_key(plaintext);
        if ct_eq(h.as_bytes(), self.master_hash.as_bytes()) {
            return Ok(Some(AuthInfo {
                key_id: "master".to_string(),
                key_type: KeyType::Master,
                alias: "master".to_string(),
                ..Default::default()
            }));
        }
        let now = self.mono_now();
        // Snapshot the eviction generation BEFORE the DB read, so an eviction
        // that lands after this point is detectable at the store below.
        let mut gen = self.evict_gen.load(Ordering::Relaxed);
        {
            let cache = self.cache.lock();
            if let Some((info, ts, _)) = cache.get(&h) {
                if now - ts < self.ttl {
                    // Budget-bound keys must always reflect the latest spend
                    // so a concurrent update_spend can immediately reject
                    // further use; other keys (no max_budget) keep the TTL
                    // cache for speed. Owner-bound keys deliberately keep
                    // the cache too (AUDIT #148): revocation does not rely on
                    // this read path — disabling a user expires their keys
                    // in place and evicts each one from the cache, so the
                    // next authenticate() misses and hits the owner check in
                    // lookup_db.
                    match info {
                        None => return Ok(None),
                        Some(i) if i.max_budget.is_none() && !Self::expired(i) => {
                            return Ok(Some(i.clone()))
                        }
                        _ => {}
                    }
                }
            }
        }
        // The cached hit above mutates nothing, so it is served with no
        // synchronisation at all — the miss path below is the only one that
        // can race a revocation.
        let mut info = self.lookup_db(&h).await?;
        if info.as_ref().is_some_and(Self::expired) {
            // An expired credential must not authenticate no matter how it
            // reached the cache. expire_keys rotates rows in place, so the
            // AuthInfo a caller cached beforehand still carries the old,
            // still-future expiry; refusing here keeps that rotation
            // authoritative for every caller.
            info = None;
        }
        // Only the miss path can race a revocation, and the generation
        // counter is what closes it (AUDIT #162): a revocation landing
        // between the lookup and the store below was erased by that store,
        // because every revocation path evicts — a no-op on an entry that is
        // absent, exactly the state an in-flight lookup leaves behind.
        // Comparing generations turns that eviction into a signal to re-read,
        // and the loop covers a revocation whose commit lands while the
        // re-read's query is already executing: that iteration's result
        // predates the revocation, so it is discarded and retried.
        while self.evict_gen.load(Ordering::Relaxed) != gen {
            gen = self.evict_gen.load(Ordering::Relaxed);
            info = self.lookup_db(&h).await?;
            if info.as_ref().is_some_and(Self::expired) {
                info = None;
            }
        }
        {
            let mut cache = self.cache.lock();
            if cache.len() >= self.max_cache_entries {
                self.sweep_locked(&mut cache, now);
            }
            let order = self.next_order.fetch_add(1, Ordering::Relaxed);
            cache.insert(h, (info.clone(), now, order));
        }
        Ok(info)
    }

    /// Port of `_lookup_db`.
    ///
    /// The owner check is the authoritative half of revocation (AUDIT #148):
    /// a key is only as live as the account that owns it. EXISTS rather than
    /// a LEFT JOIN on purpose: this fails CLOSED. A key with no owner
    /// (owner_id IS NULL — the admin-minted ones) still authenticates, but a
    /// key whose owner row is *missing* does not. An outer join would read a
    /// dangling owner as "not disabled" and let the credential through,
    /// which is the wrong default for an auth check.
    async fn lookup_db(&self, h: &str) -> Result<Option<AuthInfo>, AuthError> {
        let row = self
            .db
            .fetch_optional(
                "SELECT v.id, v.key_alias, v.models, v.max_budget, v.spend_to_date, v.rpm, v.tpm,\
                 \x20v.expires_at, v.disabled, v.owner_id, v.budget_reserved, v.priority\
                 \x20FROM vkeys v WHERE v.key_hash = :h\
                 \x20AND (v.owner_id IS NULL OR EXISTS (\
                 \x20  SELECT 1 FROM users u WHERE u.id = v.owner_id\
                 \x20  AND COALESCE(u.disabled, 0) = 0))",
                &[("h", SqlVal::text(h))],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        let cols = KeyColumns::read(&row)?;
        Ok(Some(AuthInfo {
            key_id: cols.id,
            key_type: KeyType::Virtual,
            alias: cols.alias,
            models: cols.models,
            max_budget: cols.max_budget,
            spend_to_date: cols.spend_to_date,
            rpm: cols.rpm,
            tpm: cols.tpm,
            // `float(row[7]) if row[7] else None` in the Python: a stored 0.0
            // expiry is falsy.
            expires_at: cols.expires_at.filter(|v| *v != 0.0),
            disabled: cols.disabled,
            owner_id: row.opt_text(9)?,
            budget_reserved: row.opt_real(10)?.unwrap_or(0.0),
            priority: row.opt_text(11)?,
        }))
    }

    /// Port of `evict` — drop the cached entry for a plaintext key.
    pub fn evict(&self, plaintext: &str) {
        self.drop_cached(&hash_key(plaintext));
    }

    /// Port of `invalidate_cache` — drop every cached lookup and record that
    /// an eviction happened.
    ///
    /// For bulk credential writes that bypass [`evict`](Self::evict) because
    /// they operate on hashes, not plaintexts — the backup restore path
    /// upserting ``vkeys.key_hash`` rows is the only caller. Without it a
    /// restored key 401s for up to the TTL (60s) on the stale negative entry
    /// an earlier failed lookup left behind.
    pub fn invalidate_cache(&self) {
        self.cache.lock().clear();
        self.evict_gen.fetch_add(1, Ordering::Relaxed);
    }

    /// Port of `_drop_cached` — drop the hash's entry and bump the eviction
    /// generation (AUDIT #162). Bumped even when the hash was not cached —
    /// an absent entry is exactly the state an in-flight lookup leaves
    /// behind.
    fn drop_cached(&self, h: &str) {
        self.cache.lock().remove(h);
        self.evict_gen.fetch_add(1, Ordering::Relaxed);
    }

    /// Port of `_evict_cached_key` — drop every cached AuthInfo for a key id
    /// so the next authenticate() re-reads the row. Cheap, refused path only.
    fn evict_cached_key(&self, key_id: &str) {
        self.cache
            .lock()
            .retain(|_, (info, _, _)| !matches!(info, Some(i) if i.key_id == key_id));
    }

    /// Apply a mutation to every cached `AuthInfo` for *key_id*.
    fn mutate_cached_key(&self, key_id: &str, mut f: impl FnMut(&mut AuthInfo)) {
        let mut cache = self.cache.lock();
        for (info, _, _) in cache.values_mut() {
            if let Some(i) = info {
                if i.key_id == key_id {
                    f(i);
                }
            }
        }
    }

    // -- CRUD ------------------------------------------------------------------

    /// Port of `create_key` — returns `(plaintext, key_id)`. Custom keys
    /// allowed (>= 16 chars).
    pub async fn create_key(&self, p: CreateKeyParams) -> Result<(String, String), AuthError> {
        let custom = p.custom_key.filter(|s| !s.is_empty());
        let plaintext = custom.clone().unwrap_or_else(generate_virtual_key);
        if let Some(ck) = &custom {
            if ck.chars().count() < 16 {
                return Err(AuthError::Invalid(
                    "custom key must be >= 16 characters".to_string(),
                ));
            }
        }
        let models = coerce_models(p.models.as_ref())?;
        let rpm = coerce_limit(p.rpm.as_ref(), "rpm")?;
        let tpm = coerce_limit(p.tpm.as_ref(), "tpm")?;
        let max_budget = coerce_limit(p.max_budget.as_ref(), "max_budget")?;
        let ttl_seconds = coerce_limit(p.ttl_seconds.as_ref(), "ttl_seconds")?;
        let priority = coerce_lane(p.priority.as_ref())?;
        let kid = format!("k{}", secrets_hex());
        let now = epoch_now();
        // ``ttl_seconds is not None`` (not a truthy test): 0 is rejected by
        // coerce_limit, and None is the documented "no expiry" value, so the
        // create path and the update path spell the same rule the same way
        // (AUDIT #202).
        let expires = ttl_seconds.map(|t| now + t);
        match p.owner_id.as_deref() {
            None => {
                // Un-owned keys (only the synthetic master mints them) are
                // exempt from the per-owner cap: owner_id=None names no
                // account to count them against. The playground mint bounds
                // the master's keys separately via the per-alias cap.
                self.insert_key(
                    &kid,
                    &plaintext,
                    &p.alias,
                    &models,
                    max_budget,
                    rpm,
                    tpm,
                    expires,
                    None,
                    now,
                    priority.as_deref(),
                )
                .await?;
            }
            Some(owner_id) => {
                // Cap live keys per owner. Without this a user mints
                // unbounded keys and rotates around any per-key budget or
                // rate limit. The count and the insert must not be
                // separable: count_keys awaits, so concurrent creates all
                // read the same pre-insert count and every one of them
                // passed the cap — 5 concurrent creates against
                // max_keys_per_user=1 minted 3 (AUDIT #198). The lock is
                // held across both, so the row a holder inserts is visible
                // to the next holder's count. Per owner rather than per
                // service, so two users creating keys at the same time still
                // run concurrently.
                let lock = self.owner_lock(owner_id);
                let _guard = lock.lock().await;
                if self.count_keys(Some(owner_id), None).await? >= self.max_keys_per_user as i64 {
                    return Err(AuthError::Invalid(format!(
                        "key limit reached ({} live keys); delete or expire an existing key first",
                        self.max_keys_per_user
                    )));
                }
                self.insert_key(
                    &kid,
                    &plaintext,
                    &p.alias,
                    &models,
                    max_budget,
                    rpm,
                    tpm,
                    expires,
                    Some(owner_id),
                    now,
                    priority.as_deref(),
                )
                .await?;
            }
        }
        // A failed guess of this plaintext may sit in the negative cache for
        // the TTL; evict so the freshly created key authenticates immediately.
        self.drop_cached(&hash_key(&plaintext));
        Ok((plaintext, kid))
    }

    /// Port of `_insert_key` — `ValueError("custom key already exists")` on
    /// a key-hash collision.
    #[allow(clippy::too_many_arguments)]
    async fn insert_key(
        &self,
        kid: &str,
        plaintext: &str,
        alias: &str,
        models: &[String],
        max_budget: Option<f64>,
        rpm: Option<f64>,
        tpm: Option<f64>,
        expires: Option<f64>,
        owner_id: Option<&str>,
        now: f64,
        priority: Option<&str>,
    ) -> Result<(), AuthError> {
        let models_json = serde_json::to_string(models).unwrap_or_else(|_| "[]".to_string());
        let res = self
            .db
            .execute(
                "INSERT INTO vkeys (id, key_hash, key_alias, models, max_budget,\
                 \x20spend_to_date, rpm, tpm, expires_at, disabled, owner_id, priority,\
                 \x20created_at, updated_at)\
                 \x20VALUES (:id,:h,:a,:m,:b,0,:r,:t,:e,0,:owner,:prio,:c,:c)",
                &[
                    ("id", SqlVal::text(kid)),
                    ("h", SqlVal::text(hash_key(plaintext))),
                    ("a", SqlVal::text(alias)),
                    ("m", SqlVal::text(models_json)),
                    ("b", SqlVal::Real(max_budget)),
                    ("r", num_bind(rpm)),
                    ("t", num_bind(tpm)),
                    ("e", SqlVal::Real(expires)),
                    ("owner", SqlVal::Text(owner_id.map(str::to_string))),
                    ("prio", SqlVal::Text(priority.map(str::to_string))),
                    ("c", SqlVal::real(now)),
                ],
            )
            .await;
        match res {
            Err(e) if is_unique_violation(&e) => {
                Err(AuthError::Invalid("custom key already exists".to_string()))
            }
            Err(e) => Err(e.into()),
            Ok(_) => Ok(()),
        }
    }

    /// Port of `_owner_lock` — the per-owner create lock, created on first
    /// use. Entries nobody holds are dropped on the next acquire (the port
    /// of the weak-value dictionary), so many distinct owner ids cannot grow
    /// the map; the map cannot hand out a *different* lock to a concurrent
    /// caller, because an entry is only dropped when its lock is held by
    /// nobody.
    fn owner_lock(&self, owner_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.owner_locks.lock();
        map.retain(|_, arc| Arc::strong_count(arc) > 1);
        map.entry(owner_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Port of `delete_key` — a deleted key must stop authenticating
    /// immediately, not after the TTL lapses.
    pub async fn delete_key(&self, key_id: &str) -> Result<bool, AuthError> {
        // fetch the hash first so the cache entry can be evicted
        let row = self
            .db
            .fetch_optional(
                "SELECT key_hash FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(key_id))],
            )
            .await?;
        let n = self
            .db
            .execute(
                "DELETE FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(key_id))],
            )
            .await?;
        if let Some(row) = row {
            self.drop_cached(&row.text(0)?);
        }
        Ok(n > 0)
    }

    /// Port of `get_key` — the same projection as `list_keys`.
    pub async fn get_key(&self, key_id: &str) -> Result<Option<KeyRecord>, AuthError> {
        for k in self.list_keys().await? {
            if k.id == key_id {
                return Ok(Some(k));
            }
        }
        Ok(None)
    }

    /// Port of `update_key` — patch editable fields (absent = unchanged;
    /// explicit null = clear).
    ///
    /// ``ttl_seconds`` is a relative duration (seconds from now); it is
    /// converted to an absolute ``expires_at`` epoch. ``expires_at``
    /// (absolute epoch) is still accepted for backward compatibility. When
    /// both are present, ``ttl_seconds`` wins.
    ///
    /// ``allow`` restricts the writable set. `None` (the admin path) permits
    /// every field in [`UPDATABLE_FIELDS`]; a slice permits only those names
    /// and *errors* on anything else, so a second call site cannot silently
    /// forget the owner/admin boundary (AUDIT #220).
    ///
    /// Returns the updated record, or None when the id is unknown. The cache
    /// is evicted so the new limits apply immediately.
    pub async fn update_key(
        &self,
        key_id: &str,
        fields: &Map<String, Value>,
        allow: Option<&[&str]>,
    ) -> Result<Option<KeyRecord>, AuthError> {
        if let Some(allow) = allow {
            if let Some(name) = fields.keys().find(|k| !allow.contains(&k.as_str())) {
                return Err(AuthError::Invalid(format!(
                    "field '{name}' may not be set by this actor"
                )));
            }
        }
        // (column, value) pairs with Python dict semantics: assignment to an
        // existing key overwrites in place, so ttl_seconds wins over an
        // earlier expires_at and each column appears once in SET.
        let mut sets: Vec<(&'static str, SqlVal)> = Vec::new();
        for &name in UPDATABLE_FIELDS {
            let Some(val) = fields.get(name) else {
                continue;
            };
            match name {
                "models" => {
                    let json = serde_json::to_string(&coerce_models(Some(val))?)
                        .unwrap_or_else(|_| "[]".to_string());
                    upsert_set(&mut sets, "models", SqlVal::text(json));
                }
                "ttl_seconds" => {
                    // Relative duration -> absolute epoch; ttl_seconds is not
                    // a DB column, it maps to expires_at. A non-null value is
                    // coerced (0 never reaches here — coerce_limit rejects
                    // it, because 0 could only mean "expire now" on this
                    // path while it meant "never expires" on create (AUDIT
                    // #202)). Null remains the documented way to clear an
                    // expiry.
                    let v = match coerce_limit(Some(val), "ttl_seconds")? {
                        Some(sec) => SqlVal::real(epoch_now() + sec),
                        None => SqlVal::Real(None),
                    };
                    upsert_set(&mut sets, "expires_at", v);
                }
                "priority" => {
                    // A lane is a *name*, not a number. This fell through to
                    // coerce_limit, which rejected ``interactive`` with
                    // ``priority must be a number`` — the field was in
                    // UPDATABLE_FIELDS and PATCH accepted the key, then
                    // always answered 400 and the lane could never be set
                    // through the admin API at all.
                    let v = coerce_lane(Some(val))?;
                    upsert_set(&mut sets, "priority", SqlVal::Text(v));
                }
                _ => {
                    let null_val = if name == "max_budget" || name == "expires_at" {
                        SqlVal::Real(None)
                    } else {
                        SqlVal::Int(None)
                    };
                    if val.is_null() {
                        // explicit null clears the column
                        upsert_set(&mut sets, name, null_val);
                        continue;
                    }
                    // Validate rather than letting float()/int() raise: a
                    // malformed value used to escape as an uncaught
                    // ValueError/TypeError and surface as HTTP 500, and
                    // int(1.5) silently truncated.
                    let num = coerce_limit(Some(val), name)?;
                    let v = match num {
                        None => null_val,
                        Some(n) if name == "max_budget" || name == "expires_at" => {
                            SqlVal::Real(Some(n))
                        }
                        Some(n) if n.fract() != 0.0 => {
                            return Err(AuthError::Invalid(format!(
                                "{name} must be a whole number"
                            )))
                        }
                        Some(n) => SqlVal::Int(Some(n as i64)),
                    };
                    upsert_set(&mut sets, name, v);
                }
            }
        }
        // ttl_seconds maps to expires_at; never emitted as a column.
        if sets.is_empty() {
            return self.get_key(key_id).await;
        }
        let row = self
            .db
            .fetch_optional(
                "SELECT key_hash FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(key_id))],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        let cols = sets
            .iter()
            .map(|(k, _)| format!("{k}=:{k}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut params: Vec<(&str, SqlVal)> = sets.iter().map(|(k, v)| (*k, v.clone())).collect();
        params.push(("now", SqlVal::real(epoch_now())));
        params.push(("id", SqlVal::text(key_id)));
        self.db
            .execute(
                &format!("UPDATE vkeys SET {cols}, updated_at = :now WHERE id = :id"),
                &params,
            )
            .await?;
        self.drop_cached(&row.text(0)?);
        self.get_key(key_id).await
    }

    /// Port of `set_disabled` — disable/enable a key and evict its cached
    /// auth info immediately. False when the id is unknown, so the caller
    /// can answer 404 instead of reporting success for a row that was never
    /// touched.
    pub async fn set_disabled(&self, key_id: &str, disabled: bool) -> Result<bool, AuthError> {
        let row = self
            .db
            .fetch_optional(
                "SELECT key_hash FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(key_id))],
            )
            .await?;
        let Some(row) = row else { return Ok(false) };
        self.db
            .execute(
                "UPDATE vkeys SET disabled = :d, updated_at = :now WHERE id = :id",
                &[
                    ("d", SqlVal::int(disabled as i64)),
                    ("id", SqlVal::text(key_id)),
                    ("now", SqlVal::real(epoch_now())),
                ],
            )
            .await?;
        self.drop_cached(&row.text(0)?);
        Ok(true)
    }

    /// Port of `update_spend` — add `add_cost` to the key's spend_to_date.
    ///
    /// Uses a conditional UPDATE: the row is only incremented when the
    /// resulting total would not exceed max_budget. True on a successful
    /// spend, False when the update was rejected (over-budget or unknown
    /// key). Master is a no-op (always True) so callers don't branch on key
    /// type.
    pub async fn update_spend(&self, key_id: &str, add_cost: f64) -> Result<bool, AuthError> {
        if key_id == "master" {
            return Ok(true);
        }
        if add_cost <= 0.0 {
            return Ok(true);
        }
        let n = self
            .db
            .execute(
                "UPDATE vkeys SET spend_to_date = spend_to_date + :c, updated_at = :now\
                 \x20WHERE id = :id AND (max_budget IS NULL OR spend_to_date + :c <= max_budget)",
                &[
                    ("c", SqlVal::real(add_cost)),
                    ("id", SqlVal::text(key_id)),
                    ("now", SqlVal::real(epoch_now())),
                ],
            )
            .await?;
        if n == 0 {
            return Ok(false);
        }
        // keep cached budget state fresh so budget limits are enforced
        // promptly; adjust the cached AuthInfo in place instead of a full
        // re-lookup
        self.mutate_cached_key(key_id, |i| i.spend_to_date += add_cost);
        Ok(true)
    }

    /// Port of `reserve_budget` — atomically reserve `amount` of a key's
    /// budget at admission.
    ///
    /// The post-hoc [`update_spend`](Self::update_spend) gate is a real
    /// conditional UPDATE, but it runs only *after* the upstream has served
    /// the request — the TOCTOU window spans the whole upstream call, and
    /// overspend scaled with concurrency (measured 250x at 500 concurrent;
    /// AUDIT #324). The fix is to move the cap check to admission: this
    /// method atomically moves `amount` from budget headroom into a
    /// reservation, refusing when the headroom is insufficient, so N
    /// concurrent admissions cannot all pass against headroom that only
    /// covers one of them.
    ///
    /// The reservation is a bookkeeping row separate from spend_to_date: the
    /// *gate* reads spend + reserved so admission observes every in-flight
    /// commitment, while anything that reports spend to the operator still
    /// reports only money actually billed.
    ///
    /// No-op True for master (which has no row) and non-positive amounts —
    /// the same shape update_spend uses, so callers branch identically.
    pub async fn reserve_budget(&self, key_id: &str, amount: f64) -> Result<bool, AuthError> {
        if key_id == "master" || amount <= 0.0 {
            return Ok(true);
        }
        let n = self
            .db
            .execute(
                "UPDATE vkeys SET budget_reserved = budget_reserved + :a,\
                 \x20reserved_at = :now, reservation_owner = :owner, updated_at = :now\
                 \x20WHERE id = :id AND disabled = 0\
                 \x20AND (max_budget IS NULL OR spend_to_date + budget_reserved + :a <= max_budget)",
                &[
                    ("a", SqlVal::real(amount)),
                    ("id", SqlVal::text(key_id)),
                    ("now", SqlVal::real(epoch_now())),
                    ("owner", SqlVal::text(&self.boot_id)),
                ],
            )
            .await?;
        if n == 0 {
            // Mirror update_spend's cache hygiene: the conditional write may
            // have been refused because the cached AuthInfo is stale, and a
            // stale-but-under-budget cache entry would keep admitting.
            self.evict_cached_key(key_id);
            return Ok(false);
        }
        self.mutate_cached_key(key_id, |i| i.budget_reserved += amount);
        Ok(true)
    }

    /// Port of `release_budget_reservation` — give a reservation back
    /// untouched: the request died before it could produce usage, so the
    /// headroom returns to the key.
    ///
    /// Deliberately does NOT touch spend_to_date: nothing was consumed.
    /// Conflating release with charge would bill the *estimate* for requests
    /// that never ran (AUDIT #324's follow-up hazard). The clamp keeps a
    /// crash-era stale reservation (a restart between reserve and release)
    /// from going negative — which would inflate headroom and silently
    /// disarm the cap.
    pub async fn release_budget_reservation(
        &self,
        key_id: &str,
        amount: f64,
    ) -> Result<(), AuthError> {
        if key_id == "master" || amount <= 0.0 {
            return Ok(());
        }
        self.db
            .execute(
                "UPDATE vkeys SET budget_reserved = max(budget_reserved - :a, 0),\
                 \x20reserved_at = :now, updated_at = :now WHERE id = :id",
                &[
                    ("a", SqlVal::real(amount)),
                    ("id", SqlVal::text(key_id)),
                    ("now", SqlVal::real(epoch_now())),
                ],
            )
            .await?;
        self.mutate_cached_key(key_id, |i| {
            i.budget_reserved = (i.budget_reserved - amount).max(0.0);
        });
        Ok(())
    }

    /// Port of `settle_spend` — record `cost` and release `reserved` in one
    /// unconditional write.
    ///
    /// This is the batched counterpart of release_budget_reservation +
    /// update_spend. It is deliberately unconditional: the upstream already
    /// served and billed the request, so a cap must not reject the write (the
    /// next admission reads the raised total and refuses). The reservation
    /// is decremented in the same statement, so a crash before this call
    /// leaves the reservation in place — conservative, never an overspend.
    pub async fn settle_spend(
        &self,
        key_id: &str,
        cost: f64,
        reserved: f64,
    ) -> Result<(), AuthError> {
        if key_id == "master" || (cost <= 0.0 && reserved <= 0.0) {
            return Ok(());
        }
        self.db
            .execute(
                "UPDATE vkeys SET spend_to_date = spend_to_date + :c,\
                 \x20budget_reserved = max(budget_reserved - :r, 0),\
                 \x20reserved_at = :now, updated_at = :now WHERE id = :id",
                &[
                    ("c", SqlVal::real(cost.max(0.0))),
                    ("r", SqlVal::real(reserved.max(0.0))),
                    ("id", SqlVal::text(key_id)),
                    ("now", SqlVal::real(epoch_now())),
                ],
            )
            .await?;
        // The caller (SpendBuffer::charge) has already applied this delta
        // to the cached AuthInfo. Updating it here too would double-count the
        // charge for every request served before the next authenticate()
        // cache refresh.
        Ok(())
    }

    /// Port of `_flush_spend_before_read` — make buffered charges visible
    /// before an admin read. Failures are suppressed exactly as the Python's
    /// `contextlib.suppress(Exception)`.
    async fn flush_spend_before_read(&self) {
        if let Some(buf) = self.spend_buffer() {
            let _ = buf.flush(None).await;
        }
    }

    /// Port of `apply_spend_trueup` — retroactive spend correction (pricing
    /// true-up).
    ///
    /// Unlike update_spend this is UNCONDITIONAL: the spend being applied
    /// already happened upstream, so a max_budget cap must not reject it —
    /// an over-budget key stays over budget and is simply blocked from
    /// FUTURE requests. No-op for master or non-positive deltas.
    pub async fn apply_spend_trueup(&self, key_id: &str, add_cost: f64) -> Result<(), AuthError> {
        if key_id == "master" || add_cost <= 0.0 {
            return Ok(());
        }
        self.db
            .execute(
                "UPDATE vkeys SET spend_to_date = spend_to_date + :c, updated_at = :now\
                 \x20WHERE id = :id",
                &[
                    ("c", SqlVal::real(add_cost)),
                    ("id", SqlVal::text(key_id)),
                    ("now", SqlVal::real(epoch_now())),
                ],
            )
            .await?;
        self.mutate_cached_key(key_id, |i| i.spend_to_date += add_cost);
        Ok(())
    }

    /// Port of `list_keys`.
    pub async fn list_keys(&self) -> Result<Vec<KeyRecord>, AuthError> {
        self.flush_spend_before_read().await;
        let rows = self
            .db
            .fetch_all(
                "SELECT id, key_alias, models, max_budget, spend_to_date, rpm, tpm, expires_at,\
                 \x20disabled, owner_id, budget_reserved, priority\
                 \x20FROM vkeys ORDER BY created_at DESC",
                &[],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let cols = KeyColumns::read(&r)?;
            out.push(cols.into_key_record(
                r.opt_text(9)?,
                r.opt_real(10)?.unwrap_or(0.0),
                r.opt_text(11)?,
            ));
        }
        Ok(out)
    }

    /// Port of `list_keys_for_owner`.
    pub async fn list_keys_for_owner(
        &self,
        owner_id: &str,
    ) -> Result<Vec<OwnerKeyRecord>, AuthError> {
        self.flush_spend_before_read().await;
        let rows = self
            .db
            .fetch_all(
                "SELECT id, key_alias, models, max_budget, spend_to_date, rpm, tpm, expires_at,\
                 \x20disabled, budget_reserved, priority\
                 \x20FROM vkeys WHERE owner_id = :o ORDER BY created_at DESC",
                &[("o", SqlVal::text(owner_id))],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let cols = KeyColumns::read(&r)?;
            out.push(cols.into_owner_key_record(r.opt_real(9)?.unwrap_or(0.0), r.opt_text(10)?));
        }
        Ok(out)
    }

    /// Port of `count_keys` — count live (non-expired, non-revoked) keys for
    /// an owner.
    ///
    /// `owner_id = None` selects *unowned* keys — the ones minted for admin
    /// sessions, which have a NULL owner. Those are otherwise invisible to
    /// both this query and the per-user cap in create_key, so they
    /// accumulated without bound. (``= NULL`` never matches, so unowned keys
    /// need an explicit IS NULL.)
    pub async fn count_keys(
        &self,
        owner_id: Option<&str>,
        alias: Option<&str>,
    ) -> Result<i64, AuthError> {
        let now = epoch_now();
        let owner_clause = match owner_id {
            None => "owner_id IS NULL",
            Some(_) => "owner_id = :o",
        };
        let mut sql = format!(
            "SELECT COUNT(*) FROM vkeys WHERE {owner_clause}\
             \x20AND (expires_at IS NULL OR expires_at > :now) AND COALESCE(disabled, 0) = 0"
        );
        let mut params: Vec<(&str, SqlVal)> = vec![("now", SqlVal::real(now))];
        if let Some(o) = owner_id {
            params.push(("o", SqlVal::text(o)));
        }
        if let Some(a) = alias {
            sql.push_str(" AND key_alias = :a");
            params.push(("a", SqlVal::text(a)));
        }
        let row = self.db.fetch_optional(&sql, &params).await?;
        Ok(row.map(|r| r.int(0)).transpose()?.unwrap_or(0))
    }

    /// Port of `expire_keys` — expire an owner's oldest keys, keeping the
    /// newest `keep_newest`.
    ///
    /// Caps how many live credentials one account can accumulate (e.g.
    /// playground keys minted on every login). Expiring rather than deleting
    /// preserves audit history. Returns the number expired.
    /// `owner_id = None` targets unowned keys (admin sessions), which need
    /// IS NULL — see [`count_keys`](Self::count_keys).
    ///
    /// The select and all expiry updates run inside one transaction (Python's
    /// `engine.begin()` block); on any error it rolls back and the cache is
    /// left untouched.
    pub async fn expire_keys(
        &self,
        owner_id: Option<&str>,
        alias: Option<&str>,
        keep_newest: usize,
    ) -> Result<usize, AuthError> {
        let now = epoch_now();
        let owner_clause = match owner_id {
            None => "owner_id IS NULL",
            Some(_) => "owner_id = :o",
        };
        // key_hash is selected alongside id so the expired credentials can be
        // evicted from the auth cache below; without that, the row reads
        // expired while a cached AuthInfo keeps authenticating for the whole
        // TTL (playground keys have no max_budget, so they take exactly the
        // cached branch in authenticate()).
        let mut sql = format!(
            "SELECT id, key_hash FROM vkeys WHERE {owner_clause}\
             \x20AND (expires_at IS NULL OR expires_at > :now) AND COALESCE(disabled, 0) = 0"
        );
        let mut params: Vec<(&str, SqlVal)> = vec![("now", SqlVal::real(now))];
        if let Some(o) = owner_id {
            params.push(("o", SqlVal::text(o)));
        }
        if let Some(a) = alias {
            sql.push_str(" AND key_alias = :a");
            params.push(("a", SqlVal::text(a)));
        }
        sql.push_str(" ORDER BY created_at DESC");
        let mut tx = self.db.begin().await?;
        let res: Result<Vec<String>, AuthError> = async {
            let rows = tx.fetch_all(&sql, &params).await?;
            let stale = if keep_newest >= rows.len() {
                &[][..]
            } else {
                &rows[keep_newest..]
            };
            let mut ids = Vec::with_capacity(stale.len());
            for row in stale {
                let key_id = row.text(1)?;
                tx.execute(
                    "UPDATE vkeys SET expires_at = :now, updated_at = :now WHERE id = :id",
                    &[
                        ("now", SqlVal::real(now)),
                        ("id", SqlVal::text(row.text(0)?)),
                    ],
                )
                .await?;
                ids.push(key_id);
            }
            Ok(ids)
        }
        .await;
        match res {
            Ok(key_ids) => {
                tx.commit().await?;
                for key_id in &key_ids {
                    self.drop_cached(key_id);
                }
                Ok(key_ids.len())
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// Port of `key_owner`.
    pub async fn key_owner(&self, key_id: &str) -> Result<Option<String>, AuthError> {
        let row = self
            .db
            .fetch_optional(
                "SELECT owner_id FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(key_id))],
            )
            .await?;
        match row {
            Some(r) => Ok(r.opt_text(0)?),
            None => Ok(None),
        }
    }

    /// Set the spend buffer used by admin reads (`list_keys` and
    /// `list_keys_for_owner` flush it first). Python's `Any`-typed attribute
    /// becomes the concrete `Arc<SpendBuffer>` — the modules live in the
    /// same crate, so no type looseness is needed.
    pub fn set_spend_buffer(&self, buf: Option<Arc<SpendBuffer>>) {
        *self.spend_buffer.lock() = buf;
    }

    /// The spend buffer, if spend batching is enabled.
    pub fn spend_buffer(&self) -> Option<Arc<SpendBuffer>> {
        self.spend_buffer.lock().clone()
    }

    /// `state.spend.flush_failures` on `/health` — process-lifetime count of
    /// failed spend-buffer flush cycles (0 when batching is off).
    pub fn spend_flush_failures(&self) -> i64 {
        self.spend_buffer()
            .map(|buf| buf.flush_failures.load(Ordering::Relaxed))
            .unwrap_or(0)
    }
}

/// Python dict-assignment semantics for the dynamic SET list: assigning to
/// an existing key overwrites in place (last value wins, no duplicate
/// column).
fn upsert_set(sets: &mut Vec<(&'static str, SqlVal)>, col: &'static str, v: SqlVal) {
    if let Some(e) = sets.iter_mut().find(|(k, _)| *k == col) {
        e.1 = v;
    } else {
        sets.push((col, v));
    }
}

/// Shared projection of the first nine key columns (`vkeys` admin/auth
/// queries all select them in this order).
struct KeyColumns {
    id: String,
    alias: String,
    models: Vec<String>,
    max_budget: Option<f64>,
    spend_to_date: f64,
    rpm: Option<i64>,
    tpm: Option<i64>,
    expires_at: Option<f64>,
    disabled: bool,
}

impl KeyColumns {
    fn read(row: &DbRow) -> Result<Self, AuthError> {
        Ok(KeyColumns {
            id: row.text(0)?,
            alias: row.text(1)?,
            models: parse_models(&row.text(2)?),
            max_budget: row.opt_real(3)?,
            spend_to_date: row.real(4)?,
            rpm: row.opt_num(5)?.map(|f| f as i64),
            tpm: row.opt_num(6)?.map(|f| f as i64),
            expires_at: row.opt_real(7)?,
            disabled: row.flag(8)?,
        })
    }

    fn into_key_record(
        self,
        owner_id: Option<String>,
        budget_reserved: f64,
        priority: Option<String>,
    ) -> KeyRecord {
        KeyRecord {
            id: self.id,
            alias: self.alias,
            models: self.models,
            max_budget: self.max_budget,
            spend_to_date: self.spend_to_date,
            rpm: self.rpm,
            tpm: self.tpm,
            expires_at: self.expires_at,
            disabled: self.disabled,
            owner_id,
            budget_reserved,
            priority,
        }
    }

    fn into_owner_key_record(
        self,
        budget_reserved: f64,
        priority: Option<String>,
    ) -> OwnerKeyRecord {
        OwnerKeyRecord {
            id: self.id,
            alias: self.alias,
            models: self.models,
            max_budget: self.max_budget,
            spend_to_date: self.spend_to_date,
            rpm: self.rpm,
            tpm: self.tpm,
            expires_at: self.expires_at,
            disabled: self.disabled,
            budget_reserved,
            priority,
        }
    }
}

/// The models column is only ever written by this module as JSON of a
/// validated string list, so a decode failure is unreachable; default to the
/// empty allowlist rather than propagate a decode error as a 500.
fn parse_models(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

/// Bind `rpm`/`tpm` as INTEGER for whole values — the port of Python passing
/// integer rpm/tpm and SQLite's INTEGER column affinity converting a whole
/// float at rest, so `rpm: 60.0` is stored as `60` (not `60.0` REAL) and a
/// Postgres `INTEGER` bind is never handed a `DOUBLE PRECISION` parameter.
/// Only used for the `rpm` and `tpm` columns (`max_budget`, `spend_to_date`,
/// `expires_at` bind `SqlVal::Real` directly). A fractional value stays REAL
/// exactly as SQLite's affinity would leave it.
fn num_bind(v: Option<f64>) -> SqlVal {
    match v {
        None => SqlVal::Int(None),
        Some(f) if f.fract() == 0.0 && f.abs() <= i64::MAX as f64 => SqlVal::Int(Some(f as i64)),
        Some(f) => SqlVal::Real(Some(f)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::UserService;
    use serde_json::json;
    use std::path::PathBuf;

    const MASTER: &str = "master-key-test";

    async fn mem_db() -> Db {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        Db::Sqlite(pool)
    }

    async fn svc() -> AuthService {
        let s = AuthService::with_defaults(mem_db().await, MASTER);
        s.startup().await.unwrap();
        s
    }

    /// A temp-file DB so two `AuthService`s can share one database across a
    /// simulated restart (the Python tests do this with one in-memory
    /// engine; a fresh in-memory pool here would be a different database).
    async fn file_db(tag: &str) -> (Db, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "wiwi-auth-{tag}-{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .expect("file pool");
        (Db::Sqlite(pool), path)
    }

    fn cleanup(path: &PathBuf) {
        let _ = std::fs::remove_file(path);
    }

    fn params(alias: &str) -> CreateKeyParams {
        CreateKeyParams {
            alias: alias.to_string(),
            ..Default::default()
        }
    }

    /// Direct row read — the Python tests use `svc.engine.connect()` for the
    /// same purpose.
    async fn reserved(db: &Db, key_id: &str) -> f64 {
        let row = db
            .fetch_optional(
                "SELECT budget_reserved FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(key_id))],
            )
            .await
            .unwrap()
            .expect("key row");
        row.real(0).unwrap()
    }

    async fn spend(db: &Db, key_id: &str) -> f64 {
        let row = db
            .fetch_optional(
                "SELECT spend_to_date FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(key_id))],
            )
            .await
            .unwrap()
            .expect("key row");
        row.real(0).unwrap()
    }

    /// An owned key whose owner is a real users row — the owner check fails
    /// closed, so the row must exist for the key to authenticate.
    async fn owned_key(db: &Db, svc: &AuthService, budget: f64) -> (String, String) {
        let users = UserService::new(db.clone(), "test-secret");
        users.startup().await.unwrap();
        let user = users.create_user("alice", "password123").await.unwrap();
        svc.create_key(CreateKeyParams {
            alias: "k".into(),
            max_budget: Some(json!(budget)),
            owner_id: Some(user.id),
            ..Default::default()
        })
        .await
        .unwrap()
    }

    // -- basics ------------------------------------------------------------

    #[test]
    fn coerce_limit_string_whitespace_and_underscores() {
        for (input, expected) in [
            (" 5 ", 5.0),
            ("\u{00a0}5\u{2003}", 5.0),
            ("1_0", 10.0),
            ("1_000.5_0", 1000.5),
            ("1e1_0", 10_000_000_000.0),
        ] {
            let v = json!(input);
            assert_eq!(
                coerce_limit(Some(&v), "rpm").unwrap(),
                Some(expected),
                "{input:?}"
            );
        }
        for input in [
            "_1", "1_", "1__0", "1_.0", "1._0", "1_e2", "1e_2", "+_1", "_", "  ", "abc",
        ] {
            let v = json!(input);
            let err = coerce_limit(Some(&v), "max_budget").unwrap_err();
            assert_eq!(err.to_string(), "max_budget must be a number", "{input:?}");
        }
        for input in ["nan", "inf", "-inf", "infinity", " NaN "] {
            let v = json!(input);
            let err = coerce_limit(Some(&v), "rpm").unwrap_err();
            assert_eq!(err.to_string(), "rpm must be a finite number", "{input:?}");
        }
        let neg = json!("-5");
        assert_eq!(
            coerce_limit(Some(&neg), "max_budget")
                .unwrap_err()
                .to_string(),
            "max_budget must be >= 0"
        );
        let zero = json!("0");
        assert_eq!(
            coerce_limit(Some(&zero), "rpm").unwrap_err().to_string(),
            "rpm must be > 0"
        );
    }

    #[tokio::test]
    async fn whole_rpm_and_tpm_store_as_integer() {
        let s = svc().await;
        assert_eq!(s.spend_flush_failures(), 0);
        let (_, kid) = s
            .create_key(CreateKeyParams {
                alias: "int-limits".into(),
                rpm: Some(json!(60.0)),
                tpm: Some(json!("1_0")),
                max_budget: Some(json!(5)),
                ..Default::default()
            })
            .await
            .unwrap();
        let row =
            s.db.fetch_optional(
                "SELECT typeof(rpm), typeof(tpm), typeof(max_budget) FROM vkeys WHERE id = :id",
                &[("id", SqlVal::text(&kid))],
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.text(0).unwrap(), "integer");
        assert_eq!(row.text(1).unwrap(), "integer");
        assert_eq!(row.text(2).unwrap(), "real");

        let rec = s.get_key(&kid).await.unwrap().unwrap();
        assert_eq!(rec.rpm, Some(60));
        assert_eq!(rec.tpm, Some(10));
        assert_eq!(rec.max_budget, Some(5.0));
        let listed = s
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid)
            .unwrap();
        assert_eq!(listed.rpm, Some(60));
        assert_eq!(listed.tpm, Some(10));
    }

    #[tokio::test]
    async fn sweep_drops_exactly_the_oldest_half_when_fresh() {
        let mut s = svc().await;
        s.max_cache_entries = 10;
        for i in 0..10 {
            assert!(s
                .authenticate(&format!("bogus-{i}"))
                .await
                .unwrap()
                .is_none());
        }
        assert_eq!(s.cache.lock().len(), 10);
        // The 11th distinct key triggers a sweep: all 10 entries are fresh,
        // so Python's `[:len(self._cache) // 2]` evicts indices 0..5 (5 keys),
        // then the 11th is inserted, leaving 6 cached entries.
        assert!(s.authenticate("bogus-10").await.unwrap().is_none());
        let cache = s.cache.lock();
        assert_eq!(cache.len(), 6, "sweep must drop len//2 = 5, not 6, entries");
        for i in 0..5 {
            assert!(!cache.contains_key(&hash_key(&format!("bogus-{i}"))));
        }
        for i in 5..=10 {
            assert!(cache.contains_key(&hash_key(&format!("bogus-{i}"))));
        }
    }

    #[tokio::test]
    async fn master_key_authenticates() {
        let svc = svc().await;
        let info = svc.authenticate(MASTER).await.unwrap().unwrap();
        assert_eq!(info.key_id, "master");
        assert_eq!(info.key_type, KeyType::Master);
        assert_eq!(info.alias, "master");
        assert!(!info.over_budget());
    }

    #[tokio::test]
    async fn created_key_authenticates_with_its_fields() {
        let svc = svc().await;
        let (plaintext, kid) = svc
            .create_key(CreateKeyParams {
                alias: "ci".into(),
                rpm: Some(json!(2)),
                tpm: Some(json!(1000)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(plaintext.starts_with(crate::PREFIX_VIRTUAL));
        let info = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.key_id, kid);
        assert_eq!(info.key_type, KeyType::Virtual);
        assert_eq!(info.alias, "ci");
        assert_eq!(info.rpm, Some(2));
        assert_eq!(info.tpm, Some(1000));
        assert_eq!(info.models, Vec::<String>::new());
        assert!(!info.over_budget());
        // unknown keys do not authenticate
        assert!(svc.authenticate("sk-wiwi-nope").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn created_key_not_blocked_by_negative_cache() {
        // round 3 R1: a failed guess of this plaintext may sit in the
        // negative cache; creating the key must invalidate it.
        let svc = svc().await;
        let plaintext = generate_virtual_key();
        assert!(svc.authenticate(&plaintext).await.unwrap().is_none());
        let (_p2, kid) = svc
            .create_key(CreateKeyParams {
                alias: "ci".into(),
                custom_key: Some(plaintext.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        let info = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.key_id, kid);
    }

    #[tokio::test]
    async fn custom_key_rules() {
        let svc = svc().await;
        // too short
        let err = svc
            .create_key(CreateKeyParams {
                alias: "short".into(),
                custom_key: Some("abc".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "custom key must be >= 16 characters");
        // duplicate custom key is a client error
        svc.create_key(CreateKeyParams {
            alias: "a".into(),
            custom_key: Some("0123456789abcdef".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = svc
            .create_key(CreateKeyParams {
                alias: "b".into(),
                custom_key: Some("0123456789abcdef".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "custom key already exists");
    }

    // -- AUDIT #148: owner revocation fails closed -------------------------

    #[tokio::test]
    async fn key_with_a_missing_owner_row_fails_closed() {
        let svc = svc().await;
        let (plaintext, _kid) = svc
            .create_key(CreateKeyParams {
                alias: "dangling".into(),
                owner_id: Some("u-ghost".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        // unowned (NULL) keys still authenticate, but a key whose owner row
        // is MISSING does not.
        let (_admin_p, _k) = svc.create_key(params("admin")).await.unwrap();
        assert!(svc
            .authenticate("sk-wiwi-unrelated")
            .await
            .unwrap()
            .is_none());
        assert!(
            svc.authenticate(&plaintext).await.unwrap().is_none(),
            "a dangling owner must not authenticate"
        );
    }

    #[tokio::test]
    async fn disabling_the_owner_revokes_the_key_immediately() {
        let db = mem_db().await;
        let svc = AuthService::with_defaults(db.clone(), MASTER);
        svc.startup().await.unwrap();
        let users = UserService::new(db.clone(), "test-secret");
        users.startup().await.unwrap();
        let user = users.create_user("alice", "password123").await.unwrap();
        let (plaintext, _kid) = svc
            .create_key(CreateKeyParams {
                alias: "owned".into(),
                owner_id: Some(user.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(svc.authenticate(&plaintext).await.unwrap().is_some());
        users.patch(&user.id, None, Some(true)).await.unwrap();
        // The flag was flipped underneath the auth cache, so the next
        // authenticate() must miss. The Python test evicts the cached lookup
        // here for the same reason: owner-bound keys deliberately keep the
        // TTL cache (AUDIT #148 revokes through expire_keys/evict, not by
        // forcing every authenticate to re-read the owner row).
        svc.evict(&plaintext);
        assert!(
            svc.authenticate(&plaintext).await.unwrap().is_none(),
            "disabling the owner must revoke the key at the next lookup"
        );
    }

    // -- round 6 H1/M4: conditional spend + cache freshness ------------------

    #[tokio::test]
    async fn update_spend_rejects_overbudget_atomically() {
        let svc = svc().await;
        let (plaintext, kid) = svc
            .create_key(CreateKeyParams {
                alias: "ci".into(),
                max_budget: Some(json!(10.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        // The conditional UPDATE only succeeds when the new value would
        // still be <= max_budget. A second $6 spend on a $10 budget with $5
        // spent already must be rejected.
        assert!(svc.update_spend(&kid, 5.0).await.unwrap());
        assert!(!svc.update_spend(&kid, 6.0).await.unwrap());
        let info = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.spend_to_date, 5.0, "no partial overage");
    }

    #[tokio::test]
    async fn update_spend_master_is_a_noop() {
        let svc = svc().await;
        assert!(svc.update_spend("master", 9999.0).await.unwrap());
    }

    #[tokio::test]
    async fn budget_cache_bypassed_when_max_budget_set() {
        // round 6 M4: a virtual key with max_budget must reflect DB spend
        // immediately, without waiting for the TTL.
        let svc = svc().await;
        let (plaintext, kid) = svc
            .create_key(CreateKeyParams {
                alias: "capped".into(),
                max_budget: Some(json!(10.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        let info = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.spend_to_date, 0.0);
        assert!(!info.over_budget());
        assert!(svc.update_spend(&kid, 5.0).await.unwrap());
        let again = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(
            again.spend_to_date, 5.0,
            "budget keys must not serve stale cache"
        );
        assert!(svc.update_spend(&kid, 5.0).await.unwrap());
        let over = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert!(over.over_budget(), "spend == budget flips the gate");
    }

    #[tokio::test]
    async fn max_budget_of_zero_is_a_meaningful_cap() {
        // round 163 control: 0 is NOT swept up by the "must be > 0" rule.
        let svc = svc().await;
        let (plaintext, kid) = svc
            .create_key(CreateKeyParams {
                alias: "broke".into(),
                max_budget: Some(json!(0)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            svc.get_key(&kid).await.unwrap().unwrap().max_budget,
            Some(0.0)
        );
        let info = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert!(info.over_budget());
    }

    // -- round 163/202: zero limits and ttl semantics -----------------------

    #[tokio::test]
    async fn zero_key_limits_are_rejected_on_both_paths() {
        let svc = svc().await;
        for field in ["rpm", "tpm"] {
            let err = svc
                .create_key(CreateKeyParams {
                    alias: "parked".into(),
                    rpm: if field == "rpm" { Some(json!(0)) } else { None },
                    tpm: if field == "tpm" { Some(json!(0)) } else { None },
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), format!("{field} must be > 0"));
        }
        // update path shares the coercion — and the rejected patch is not
        // stored
        let (_p, kid) = svc.create_key(params("k")).await.unwrap();
        let mut fields = Map::new();
        fields.insert("rpm".to_string(), json!(0));
        let err = svc.update_key(&kid, &fields, None).await.unwrap_err();
        assert_eq!(err.to_string(), "rpm must be > 0");
        assert_eq!(svc.get_key(&kid).await.unwrap().unwrap().rpm, None);
    }

    #[tokio::test]
    async fn negative_fractional_and_boolean_limits_are_rejected() {
        let svc = svc().await;
        let err = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                rpm: Some(json!(-1)),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "rpm must be >= 0");
        let err = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                max_budget: Some(json!(true)),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "max_budget must be a number, not a boolean"
        );
        let err = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                max_budget: Some(json!("nan".to_string())),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "max_budget must be a finite number");
        // a numeric string coerces, mirroring Python float("5")
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                rpm: Some(json!("5")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(svc.get_key(&kid).await.unwrap().unwrap().rpm, Some(5));
    }

    #[tokio::test]
    async fn fractional_rpm_on_update_is_rejected() {
        let svc = svc().await;
        let (_p, kid) = svc.create_key(params("k")).await.unwrap();
        let mut fields = Map::new();
        fields.insert("rpm".to_string(), json!(2.5));
        let err = svc.update_key(&kid, &fields, None).await.unwrap_err();
        assert_eq!(err.to_string(), "rpm must be a whole number");
        // max_budget legitimately stays fractional
        let mut fields = Map::new();
        fields.insert("max_budget".to_string(), json!(10.5));
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert_eq!(row.max_budget, Some(10.5));
    }

    #[tokio::test]
    async fn ttl_zero_behaves_identically_on_create_and_update() {
        // round 202: the same value must be rejected for the same stated
        // reason on both paths.
        let svc = svc().await;
        let err = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                ttl_seconds: Some(json!(0)),
                ..Default::default()
            })
            .await
            .unwrap_err();
        let create_msg = err.to_string();
        assert_eq!(create_msg, "ttl_seconds must be > 0");
        let (_p, kid) = svc.create_key(params("k")).await.unwrap();
        let mut fields = Map::new();
        fields.insert("ttl_seconds".to_string(), json!(0));
        let err = svc.update_key(&kid, &fields, None).await.unwrap_err();
        assert_eq!(err.to_string(), create_msg);
        assert!(
            svc.get_key(&kid)
                .await
                .unwrap()
                .unwrap()
                .expires_at
                .is_none(),
            "the rejected patch set an expiry anyway"
        );
    }

    #[tokio::test]
    async fn none_still_clears_and_omitted_still_means_never() {
        let svc = svc().await;
        let (_p, omitted) = svc.create_key(params("omitted")).await.unwrap();
        let (_p, explicit_none) = svc
            .create_key(CreateKeyParams {
                alias: "explicit".into(),
                ttl_seconds: Some(Value::Null),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(svc
            .get_key(&omitted)
            .await
            .unwrap()
            .unwrap()
            .expires_at
            .is_none());
        assert!(svc
            .get_key(&explicit_none)
            .await
            .unwrap()
            .unwrap()
            .expires_at
            .is_none());

        let (_p, timed) = svc
            .create_key(CreateKeyParams {
                alias: "timed".into(),
                ttl_seconds: Some(json!(3600)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            svc.get_key(&timed)
                .await
                .unwrap()
                .unwrap()
                .expires_at
                .unwrap()
                > epoch_now()
        );
        let mut fields = Map::new();
        fields.insert("ttl_seconds".to_string(), Value::Null);
        assert!(svc
            .update_key(&timed, &fields, None)
            .await
            .unwrap()
            .unwrap()
            .expires_at
            .is_none());
    }

    #[tokio::test]
    async fn positive_ttl_is_relative_on_both_paths() {
        let svc = svc().await;
        let (_p, kid) = svc.create_key(params("k")).await.unwrap();
        let before = epoch_now();
        let mut fields = Map::new();
        fields.insert("ttl_seconds".to_string(), json!(60));
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert!(row.expires_at.unwrap() > before + 55.0);
        // absolute expires_at is still accepted
        let mut fields = Map::new();
        fields.insert("expires_at".to_string(), json!(2_000_000_000.0));
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert_eq!(row.expires_at, Some(2_000_000_000.0));
        // both present: ttl_seconds wins
        let mut fields = Map::new();
        fields.insert("expires_at".to_string(), json!(1_000_000_000.0));
        fields.insert("ttl_seconds".to_string(), json!(120));
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert!(row.expires_at.unwrap() > epoch_now() + 60.0);
    }

    // -- AUDIT #324: the reserve/reconcile/refund protocol -------------------

    #[tokio::test]
    async fn reserve_refund_round_trip() {
        let svc = svc().await;
        let (plaintext, kid) = svc
            .create_key(CreateKeyParams {
                alias: "r".into(),
                max_budget: Some(json!(1.0)),
                ..Default::default()
            })
            .await
            .unwrap();

        assert!(svc.reserve_budget(&kid, 0.4).await.unwrap());
        let mid = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(mid.budget_reserved, 0.4);
        // Admission is where the cap binds now: 0.4 reserved + 0.7 asked > 1.0
        // must be refused BEFORE any upstream work, though either alone fits.
        assert!(!svc.reserve_budget(&kid, 0.7).await.unwrap());

        // The actual cost 0.7 is charged through the normal conditional
        // update_spend — the caller releases the reservation around it, so
        // the charge is tested against spend alone and the reservation never
        // double-counts (the record_spend convention).
        svc.release_budget_reservation(&kid, 0.4).await.unwrap();
        assert!(svc.update_spend(&kid, 0.7).await.unwrap());
        let mid2 = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(mid2.spend_to_date, 0.7);
        assert_eq!(mid2.budget_reserved, 0.0);
        assert!(!mid2.over_budget());
        assert!(
            !svc.reserve_budget(&kid, 0.4).await.unwrap(),
            "0.7+0.4 > 1.0"
        );
        assert!(
            svc.reserve_budget(&kid, 0.3).await.unwrap(),
            "0.7+0.3 <= 1.0"
        );
        let mid3 = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert!(mid3.over_budget(), "headroom now fully committed");

        // A fresh key: release-without-usage gives the headroom back wholesale.
        let (p2, kid2) = svc
            .create_key(CreateKeyParams {
                alias: "r2".into(),
                max_budget: Some(json!(1.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(svc.reserve_budget(&kid2, 0.5).await.unwrap());
        svc.release_budget_reservation(&kid2, 0.5).await.unwrap(); // died before usage
        let mid4 = svc.authenticate(&p2).await.unwrap().unwrap();
        assert_eq!(mid4.spend_to_date, 0.0);
        assert_eq!(mid4.budget_reserved, 0.0);
        assert!(svc.reserve_budget(&kid2, 0.5).await.unwrap());
    }

    #[tokio::test]
    async fn concurrent_reserves_cannot_oversubscribe_headroom() {
        // The atomicity unit: N concurrent reserves against headroom for one
        // must admit exactly one (AUDIT #324).
        let svc = Arc::new(svc().await);
        let (plaintext, kid) = svc
            .create_key(CreateKeyParams {
                alias: "tiny".into(),
                max_budget: Some(json!(0.001)),
                ..Default::default()
            })
            .await
            .unwrap();
        let info = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.max_budget, Some(0.001));

        let mut joins = Vec::new();
        for _ in 0..5 {
            let svc = Arc::clone(&svc);
            let kid = kid.clone();
            joins.push(tokio::spawn(async move {
                svc.reserve_budget(&kid, 0.0006).await.unwrap()
            }));
        }
        let mut admitted = 0usize;
        for j in joins {
            if j.await.unwrap() {
                admitted += 1;
            }
        }
        assert_eq!(admitted, 1, "headroom for exactly one reserve admitted");
        // The one winner's reservation leaves 0.0004 of headroom: filling it
        // pushes spend+reserved to exactly the cap, which must flip the
        // admission gate (spend_to_date alone is still 0).
        assert!(svc.reserve_budget(&kid, 0.0004).await.unwrap());
        let after = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert!(
            after.over_budget(),
            "a key whose headroom is fully reserved must fail the admission gate"
        );
    }

    #[tokio::test]
    async fn reservation_does_not_double_count_spend() {
        // The gate reads spend + reserved; reporting reads spend only. If the
        // reconcile double-counted, operators would see money never billed.
        let svc = svc().await;
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "acc".into(),
                max_budget: Some(json!(2.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(svc.reserve_budget(&kid, 0.3).await.unwrap());
        svc.release_budget_reservation(&kid, 0.3).await.unwrap();
        assert!(svc.update_spend(&kid, 0.1).await.unwrap());
        let row = svc
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid)
            .unwrap();
        assert_eq!(
            row.spend_to_date, 0.1,
            "spend must not report the reservation"
        );
        assert_eq!(row.budget_reserved, 0.0);
    }

    #[tokio::test]
    async fn settle_spend_is_unconditional_over_the_cap() {
        let svc = svc().await;
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "s".into(),
                max_budget: Some(json!(1.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(svc.update_spend(&kid, 0.9).await.unwrap());
        // over the cap, but the upstream already billed it — must be written
        svc.settle_spend(&kid, 0.5, 0.0).await.unwrap();
        assert_eq!(spend(&svc.db, &kid).await, 1.4);
        // the reservation is released in the same statement
        assert!(svc.reserve_budget(&kid, 0.0).await.unwrap()); // no-op true
        svc.settle_spend(&kid, 0.0, 0.3).await.unwrap();
        assert_eq!(reserved(&svc.db, &kid).await, 0.0);
    }

    #[tokio::test]
    async fn apply_spend_trueup_is_unconditional() {
        let svc = svc().await;
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "t".into(),
                max_budget: Some(json!(1.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(svc.update_spend(&kid, 0.9).await.unwrap());
        svc.apply_spend_trueup(&kid, 0.5).await.unwrap();
        assert_eq!(spend(&svc.db, &kid).await, 1.4);
        assert!(
            !svc.update_spend(&kid, 0.1).await.unwrap(),
            "future requests on the over-budget key are still refused"
        );
    }

    // -- AUDIT #391: startup reservation reconcile -----------------------------

    #[tokio::test]
    async fn a_crashed_reservation_is_cleared_on_startup() {
        let (db, path) = file_db("reclaim").await;
        let first = AuthService::with_defaults(db.clone(), MASTER);
        first.startup().await.unwrap();
        let (plaintext, kid) = owned_key(&db, &first, 1.0).await;

        // Reserve the whole cap, then "crash": no release call ever runs.
        assert!(first.reserve_budget(&kid, 1.0).await.unwrap());
        assert_eq!(reserved(&db, &kid).await, 1.0);

        // A new process boots on the same database.
        let restarted = AuthService::with_defaults(db.clone(), MASTER);
        restarted.startup().await.unwrap();
        assert_eq!(
            reserved(&db, &kid).await,
            0.0,
            "a stranded reservation survived startup — the key is refused with 402 having spent $0.00"
        );
        // And the key actually works again rather than merely reporting clean.
        let info = restarted.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.budget_reserved, 0.0);
        assert_eq!(info.spend_to_date, 0.0);
        assert!(!info.over_budget());
        cleanup(&path);
    }

    #[tokio::test]
    async fn startup_zeroing_preserves_real_spend() {
        let (db, path) = file_db("keepspend").await;
        let first = AuthService::with_defaults(db.clone(), MASTER);
        first.startup().await.unwrap();
        let (_p, kid) = owned_key(&db, &first, 10.0).await;

        // Real money spent, plus a reservation stranded by the crash.
        assert!(first.update_spend(&kid, 3.0).await.unwrap());
        assert!(first.reserve_budget(&kid, 1.0).await.unwrap());

        let restarted = AuthService::with_defaults(db.clone(), MASTER);
        restarted.startup().await.unwrap();
        assert_eq!(
            spend(&db, &kid).await,
            3.0,
            "reconciliation erased real spend"
        );
        assert_eq!(
            reserved(&db, &kid).await,
            0.0,
            "the stranded reservation was not cleared"
        );
        cleanup(&path);
    }

    #[tokio::test]
    async fn startup_is_idempotent() {
        let svc = svc().await;
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "idem".into(),
                max_budget: Some(json!(4.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(svc.reserve_budget(&kid, 4.0).await.unwrap());
        svc.startup().await.unwrap(); // second pass
        svc.startup().await.unwrap(); // and a third
        assert_eq!(reserved(&svc.db, &kid).await, 0.0);
        let count = svc
            .db
            .fetch_optional("SELECT COUNT(*) FROM vkeys", &[])
            .await
            .unwrap()
            .unwrap()
            .int(0)
            .unwrap();
        assert_eq!(count, 1, "reconciliation duplicated or dropped key rows");
    }

    #[tokio::test]
    async fn shared_db_startup_keeps_a_live_siblings_reservation() {
        let (db, path) = file_db("shared-live").await;
        let first = AuthService::new(db.clone(), MASTER, 50, true, 600.0);
        first.startup().await.unwrap();
        let (_p, kid) = owned_key(&db, &first, 10.0).await;
        assert!(first.reserve_budget(&kid, 1.0).await.unwrap());

        let second = AuthService::new(db.clone(), MASTER, 50, true, 600.0);
        second.startup().await.unwrap();
        assert_eq!(
            reserved(&db, &kid).await,
            1.0,
            "a blanket reset erased a LIVE sibling's reservation and re-opened the AUDIT #324 overspend window"
        );
        cleanup(&path);
    }

    #[tokio::test]
    async fn shared_db_startup_reclaims_a_stale_reservation() {
        let (db, path) = file_db("shared-stale").await;
        let first = AuthService::new(db.clone(), MASTER, 50, true, 600.0);
        first.startup().await.unwrap();
        let (_p, kid) = owned_key(&db, &first, 10.0).await;
        assert!(first.reserve_budget(&kid, 1.0).await.unwrap());
        // backdate the reservation past the 600s stale horizon
        first
            .db
            .execute(
                "UPDATE vkeys SET reserved_at = :t WHERE id = :id",
                &[
                    ("t", SqlVal::real(epoch_now() - 1200.0)),
                    ("id", SqlVal::text(&kid)),
                ],
            )
            .await
            .unwrap();

        let second = AuthService::new(db.clone(), MASTER, 50, true, 600.0);
        second.startup().await.unwrap();
        assert_eq!(reserved(&db, &kid).await, 0.0);
        cleanup(&path);
    }

    // -- round 10/16/198: per-owner caps and unowned-key accounting ----------

    #[tokio::test]
    async fn count_keys_scopes_to_owner() {
        let svc = svc().await;
        svc.create_key(CreateKeyParams {
            alias: "u1a".into(),
            owner_id: Some("u1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        svc.create_key(CreateKeyParams {
            alias: "u1b".into(),
            owner_id: Some("u1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        svc.create_key(CreateKeyParams {
            alias: "u2a".into(),
            owner_id: Some("u2".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(svc.count_keys(Some("u1"), None).await.unwrap(), 2);
        assert_eq!(svc.count_keys(Some("u2"), None).await.unwrap(), 1);
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn unowned_key_accounting_uses_is_null() {
        // round 16: owner_id=None selects NULL-owner rows, not all rows.
        // ``WHERE owner_id = NULL`` matches nothing, so a naive
        // implementation silently returns 0 and the cap never fires.
        let svc = svc().await;
        svc.create_key(params("playground")).await.unwrap(); // unowned
        svc.create_key(params("playground")).await.unwrap(); // unowned
        svc.create_key(CreateKeyParams {
            alias: "playground".into(),
            owner_id: Some("u1".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        assert_eq!(svc.count_keys(None, Some("playground")).await.unwrap(), 2);
        assert_eq!(
            svc.count_keys(Some("u1"), Some("playground"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 2);
        // the alias filter combines with the IS NULL owner clause
        svc.create_key(params("production")).await.unwrap();
        assert_eq!(svc.count_keys(None, Some("production")).await.unwrap(), 1);
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn expire_keys_keeps_the_newest_and_evicts_the_cache() {
        let svc = svc().await;
        let mut plaintexts = Vec::new();
        for _ in 0..4 {
            let (p, _) = svc.create_key(params("playground")).await.unwrap();
            plaintexts.push(p);
        }
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 4);
        let expired = svc.expire_keys(None, None, 2).await.unwrap();
        assert_eq!(expired, 2);
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 2);
        // the two oldest were expired; both stop authenticating immediately
        // (unowned keys have no max_budget, so they take the cached branch —
        // only the eviction makes this immediate)
        assert!(svc.authenticate(&plaintexts[0]).await.unwrap().is_none());
        assert!(svc.authenticate(&plaintexts[1]).await.unwrap().is_none());
        assert!(svc.authenticate(&plaintexts[2]).await.unwrap().is_some());
        assert!(svc.authenticate(&plaintexts[3]).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn expire_keys_rolls_back_partial_updates_on_failure() {
        let svc = svc().await;
        for _ in 0..4 {
            svc.create_key(params("playground")).await.unwrap();
        }
        let ids = svc
            .db
            .fetch_all("SELECT id FROM vkeys", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.text(0).unwrap())
            .collect::<Vec<_>>();
        // Fail UPDATEs for one specific key via a SQLite trigger: the other
        // rows updated earlier in the loop must still roll back atomically.
        svc.db
            .execute(
                &format!(
                    "CREATE TRIGGER fail_expire BEFORE UPDATE ON vkeys \
                     WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'boom'); END",
                    ids[2]
                ),
                &[],
            )
            .await
            .unwrap();
        assert!(svc.expire_keys(None, None, 0).await.is_err());
        // All 4 keys remain live (unexpired) after rollback.
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 4);
        let expired_rows = svc
            .db
            .fetch_all(
                "SELECT COUNT(*) FROM vkeys WHERE expires_at IS NOT NULL",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(expired_rows[0].int(0).unwrap(), 0);
        svc.db
            .execute("DROP TRIGGER fail_expire", &[])
            .await
            .unwrap();
        assert_eq!(svc.expire_keys(None, None, 2).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn expire_keys_none_does_not_touch_owned() {
        let svc = svc().await;
        for _ in 0..3 {
            svc.create_key(params("playground")).await.unwrap();
        }
        svc.create_key(CreateKeyParams {
            alias: "playground".into(),
            owner_id: Some("u1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        svc.expire_keys(None, None, 1).await.unwrap();
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 1);
        // u1's key is untouched even though it would be the oldest overall.
        assert_eq!(svc.count_keys(Some("u1"), None).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn expired_keys_do_not_consume_the_cap() {
        // round 10: expiring keys frees capacity; the cap counts *live* keys.
        let svc = AuthService::new(mem_db().await, MASTER, 2, false, 600.0);
        svc.startup().await.unwrap();
        let (_p1, k1) = svc
            .create_key(CreateKeyParams {
                alias: "old".into(),
                owner_id: Some("u1".into()),
                ttl_seconds: Some(json!(3600)),
                ..Default::default()
            })
            .await
            .unwrap();
        let (_p2, _k2) = svc
            .create_key(CreateKeyParams {
                alias: "new".into(),
                owner_id: Some("u1".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        // backdate k1's expiry through the absolute-epoch path
        let mut fields = Map::new();
        fields.insert("expires_at".to_string(), json!(epoch_now() - 10.0));
        svc.update_key(&k1, &fields, None).await.unwrap();
        assert_eq!(svc.count_keys(Some("u1"), None).await.unwrap(), 1);
        // the expired key freed a slot
        svc.create_key(CreateKeyParams {
            alias: "third".into(),
            owner_id: Some("u1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = svc
            .create_key(CreateKeyParams {
                alias: "fourth".into(),
                owner_id: Some("u1".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "key limit reached (2 live keys); delete or expire an existing key first"
        );
    }

    #[tokio::test]
    async fn concurrent_creates_respect_the_per_owner_cap() {
        // round 198: five simultaneous creates against a cap of one must mint
        // exactly one.
        let svc = Arc::new(AuthService::new(mem_db().await, MASTER, 1, false, 600.0));
        svc.startup().await.unwrap();
        let mut joins = Vec::new();
        for i in 0..5 {
            let svc = Arc::clone(&svc);
            joins.push(tokio::spawn(async move {
                svc.create_key(CreateKeyParams {
                    alias: format!("k{i}"),
                    owner_id: Some("u1".into()),
                    ..Default::default()
                })
                .await
            }));
        }
        let mut minted = 0;
        let mut refused = 0;
        for j in joins {
            match j.await.unwrap() {
                Ok(_) => minted += 1,
                Err(e) => {
                    refused += 1;
                    assert!(
                        e.to_string().contains("key limit reached"),
                        "wrong refusal: {e}"
                    );
                }
            }
        }
        assert_eq!(minted, 1, "the cap admitted {minted} concurrent creates");
        assert_eq!(refused, 4);
        assert_eq!(svc.count_keys(Some("u1"), None).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn concurrent_creates_for_different_owners_all_succeed() {
        // round 198 control: the cap is per owner, so one owner's cap must
        // not block another.
        let svc = Arc::new(AuthService::new(mem_db().await, MASTER, 1, false, 600.0));
        svc.startup().await.unwrap();
        let mut joins = Vec::new();
        for i in 0..5 {
            let svc = Arc::clone(&svc);
            joins.push(tokio::spawn(async move {
                svc.create_key(CreateKeyParams {
                    alias: format!("k{i}"),
                    owner_id: Some(format!("u{i}")),
                    ..Default::default()
                })
                .await
                .unwrap()
            }));
        }
        for (i, j) in joins.into_iter().enumerate() {
            j.await.unwrap();
            assert_eq!(
                svc.count_keys(Some(&format!("u{i}")), None).await.unwrap(),
                1
            );
        }
        // admin (unowned) keys are exempt from the cap
        svc.create_key(params("admin-1")).await.unwrap();
        svc.create_key(params("admin-2")).await.unwrap();
        assert_eq!(svc.count_keys(None, None).await.unwrap(), 2);
    }

    // -- update_key surface ----------------------------------------------------

    #[tokio::test]
    async fn update_key_owner_allow_list_refuses_operator_fields() {
        // AUDIT #220: an owner may not change operator controls; the refusal
        // errors rather than silently ignoring the field.
        let svc = svc().await;
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                owner_id: Some("u1".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut fields = Map::new();
        fields.insert("max_budget".to_string(), json!(5.0));
        let err = svc
            .update_key(&kid, &fields, Some(OWNER_FACING_FIELDS))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "field 'max_budget' may not be set by this actor"
        );
        // nothing was written by the refused patch
        assert_eq!(svc.get_key(&kid).await.unwrap().unwrap().max_budget, None);
    }

    #[tokio::test]
    async fn update_key_patches_fields_and_applies_immediately() {
        let svc = svc().await;
        let (plaintext, kid) = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                rpm: Some(json!(2)),
                ..Default::default()
            })
            .await
            .unwrap();
        let info = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.rpm, Some(2));
        let mut fields = Map::new();
        fields.insert("rpm".to_string(), json!(5));
        fields.insert("tpm".to_string(), json!(100));
        fields.insert("models".to_string(), json!(["gpt-4o"]));
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert_eq!(row.rpm, Some(5));
        assert_eq!(row.tpm, Some(100));
        assert_eq!(row.models, vec!["gpt-4o".to_string()]);
        // cache was evicted: the new limits apply immediately
        let again = svc.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(again.rpm, Some(5));
        // explicit null clears
        let mut fields = Map::new();
        fields.insert("rpm".to_string(), Value::Null);
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert_eq!(row.rpm, None);
        // unknown id
        assert!(svc
            .update_key("k-missing", &fields, None)
            .await
            .unwrap()
            .is_none());
        // empty patch returns the row unchanged
        let row = svc
            .update_key(&kid, &Map::new(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.id, kid);
    }

    #[tokio::test]
    async fn priority_lane_is_a_string_name() {
        // round 145: a lane is a *name*, not a number — numbers are rejected
        // and never written.
        let svc = svc().await;
        let err = svc
            .create_key(CreateKeyParams {
                alias: "k".into(),
                priority: Some(json!(2)),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "priority must be a lane name string");
        let (_p, kid) = svc.create_key(params("k")).await.unwrap();
        let mut fields = Map::new();
        fields.insert("priority".to_string(), json!(2));
        let err = svc.update_key(&kid, &fields, None).await.unwrap_err();
        assert_eq!(err.to_string(), "priority must be a lane name string");
        assert!(
            svc.get_key(&kid).await.unwrap().unwrap().priority.is_none(),
            "a rejected lane name must not have been written"
        );
        // a valid lane lands
        let mut fields = Map::new();
        fields.insert("priority".to_string(), json!("interactive"));
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert_eq!(row.priority.as_deref(), Some("interactive"));
        // whitespace-only is rejected; null clears
        let mut fields = Map::new();
        fields.insert("priority".to_string(), json!("  "));
        assert!(svc.update_key(&kid, &fields, None).await.is_err());
        let mut fields = Map::new();
        fields.insert("priority".to_string(), Value::Null);
        let row = svc.update_key(&kid, &fields, None).await.unwrap().unwrap();
        assert_eq!(row.priority, None);
    }

    #[tokio::test]
    async fn owner_projection_reports_priority_and_budget_reserved() {
        // round 145: the tenant-facing projection dropped two live columns
        // (priority and budget_reserved); the two projections must not drift.
        let db = mem_db().await;
        let svc = AuthService::with_defaults(db.clone(), MASTER);
        svc.startup().await.unwrap();
        let users = UserService::new(db.clone(), "test-secret");
        users.startup().await.unwrap();
        let user = users.create_user("alice", "password123").await.unwrap();
        let (_p, key_id) = svc
            .create_key(CreateKeyParams {
                owner_id: Some(user.id.clone()),
                alias: "tenant".into(),
                max_budget: Some(json!(10.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut fields = Map::new();
        fields.insert("priority".to_string(), json!("interactive"));
        svc.update_key(&key_id, &fields, None).await.unwrap();
        assert!(svc.reserve_budget(&key_id, 1.5).await.unwrap());

        let rows = svc.list_keys_for_owner(&user.id).await.unwrap();
        let row = rows.iter().find(|r| r.id == key_id).unwrap();
        assert_eq!(row.priority.as_deref(), Some("interactive"));
        assert_eq!(row.budget_reserved, 1.5);
        // same row through the admin projection: no drift between the two
        let admin = svc
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == key_id)
            .unwrap();
        assert_eq!(admin.priority, row.priority);
        assert_eq!(admin.budget_reserved, row.budget_reserved);
    }

    // -- models coercion --------------------------------------------------------

    #[tokio::test]
    async fn models_bare_string_is_not_iterated_per_character() {
        let svc = svc().await;
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "m".into(),
                models: Some(json!("abc")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            svc.get_key(&kid).await.unwrap().unwrap().models,
            vec!["abc".to_string()],
            "a bare string was iterated into per-character entries"
        );
        // list of strings is fine; non-strings are client errors
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "m2".into(),
                models: Some(json!(["a", "b"])),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            svc.get_key(&kid).await.unwrap().unwrap().models,
            vec!["a".to_string(), "b".to_string()]
        );
        for bad in [json!(5), json!([1]), json!({})] {
            let err = svc
                .create_key(CreateKeyParams {
                    alias: "bad".into(),
                    models: Some(bad.clone()),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "models must be a list of strings");
        }
    }

    // -- lifecycle --------------------------------------------------------------

    #[tokio::test]
    async fn delete_and_disable_stop_authenticating_immediately() {
        let svc = svc().await;
        let (p1, k1) = svc.create_key(params("a")).await.unwrap();
        let (p2, k2) = svc.create_key(params("b")).await.unwrap();
        // populate the cache first (both take the cached branch without a
        // max_budget)
        assert!(svc.authenticate(&p1).await.unwrap().is_some());
        assert!(svc.authenticate(&p2).await.unwrap().is_some());
        assert!(svc.set_disabled(&k1, true).await.unwrap());
        let info = svc.authenticate(&p1).await.unwrap().unwrap();
        assert!(
            info.disabled,
            "the request path reads disabled from AuthInfo"
        );
        assert!(
            svc.set_disabled(&k1, false).await.unwrap(),
            "re-enable touches a live row"
        );
        assert!(!svc.authenticate(&p1).await.unwrap().unwrap().disabled);
        assert!(svc.delete_key(&k2).await.unwrap());
        assert!(svc.authenticate(&p2).await.unwrap().is_none());
        assert!(
            !svc.delete_key(&k2).await.unwrap(),
            "second delete: no row touched"
        );
        assert!(!svc.set_disabled("k-missing", true).await.unwrap());
        // evict() drops a plaintext's entry (the admin PATCH path)
        assert!(svc.authenticate(&p1).await.unwrap().is_some());
        svc.evict(&p1);
        // re-read still works (the entry was dropped, not the key)
        assert!(svc.authenticate(&p1).await.unwrap().is_some());
        svc.invalidate_cache();
        assert!(svc.authenticate(&p1).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn key_owner_round_trip() {
        let svc = svc().await;
        let (_p, kid) = svc
            .create_key(CreateKeyParams {
                alias: "o".into(),
                owner_id: Some("u9".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(svc.key_owner(&kid).await.unwrap().as_deref(), Some("u9"));
        let (_p, unowned) = svc.create_key(params("n")).await.unwrap();
        assert_eq!(svc.key_owner(&unowned).await.unwrap(), None);
    }
}

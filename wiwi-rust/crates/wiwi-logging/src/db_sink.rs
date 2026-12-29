//! Port of 'wiwi/logging_core/db_sink.py' — DB persistence for the request
//! and audit log streams (batched writes), on sqlx.
//!
//! Dialect notes (the Python drives one SQLAlchemy AsyncEngine over SQLite
//! and Postgres): the engine is [LogDb], a local dialect-neutral enum — this
//! crate deliberately does not depend on wiwi-auth (which owns the auth-side
//! Db), so the named-:param to ?/$N translation lives here too, mirroring the
//! auth crate's compiler. SQLAlchemy's expanding bindparam ("key_id IN
//! :kids") is carried by [Val::Texts].
//!
//! Transactions ([LogTx]) preserve the Python's engine.begin() blocks — most
//! importantly rollup_and_prune, whose aggregate and delete share ONE
//! transaction so a crash between them can neither lose rows nor
//! double-count them on the next run.
//!
//! Postgres parity: every statement is shared verbatim between the two arms
//! (the Python's if-self._is_pg branches differ only in DDL and the
//! column-introspection query). Postgres integers have three widths while
//! SQLite stores all of them in 8 bytes, so `LogRow::opt_num` tries INT8, INT4
//! and INT2 in turn — an INT8-only decode of the shipped `SERIAL`/`INTEGER`
//! columns fails the whole query (covered by `tests/pg_int_widths.rs`, which is
//! opt-in via `WIWI_TEST_PG_URL`).

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use serde_json::{Map, Value};
use sqlx::postgres::{PgPool, PgRow};
use sqlx::sqlite::{SqlitePool, SqliteRow};
use sqlx::Row;

use crate::events::{now_epoch_s, LogEvent};
use crate::hist::{self, Hist};
use crate::stats::{round_to, sample_ratio, VALID_METRICS};

// ---------------------------------------------------------------------------
// dialect-neutral plumbing (SQLAlchemy AsyncEngine -> LogDb)
// ---------------------------------------------------------------------------

/// A typed bind value, mirroring how SQLAlchemy binds per dialect.
///
/// Texts is the expanding IN list (sa.bindparam("kids", expanding=True)) —
/// one placeholder per element.
#[derive(Debug, Clone)]
pub enum Val {
    Text(Option<String>),
    Real(Option<f64>),
    Int(Option<i64>),
    Texts(Vec<String>),
}

impl Val {
    pub fn text(s: impl Into<String>) -> Self {
        Val::Text(Some(s.into()))
    }
    pub fn real(f: f64) -> Self {
        Val::Real(Some(f))
    }
    pub fn int(i: i64) -> Self {
        Val::Int(Some(i))
    }
}

fn val_of<'a>(params: &'a [(&'a str, Val)], name: &str) -> &'a Val {
    let found = params
        .iter()
        .find(|(k, _)| *k == name)
        .unwrap_or_else(|| panic!("unbound query parameter :{name}"));
    &found.1
}

/// Translate SQLAlchemy-style :name parameters into the dialect's bind
/// syntax: '?' positional for SQLite (one bind per occurrence, exactly as
/// SQLAlchemy compiles repeats), '$N' for Postgres (deduplicated per name).
/// An expanding list renders '(?, ?, ...)' / '($1, $2, ...)' — the parens
/// the compiled IN (...) needs. None of the ported SQL contains '::'
/// casts or colons inside string literals (same constraint as the auth
/// crate's translator), and the SQL text is pure ASCII.
fn translate_named(sql: &str, pg: bool, params: &[(&str, Val)]) -> (String, Vec<Val>) {
    let mut out = String::with_capacity(sql.len() + 16);
    let mut binds: Vec<Val> = Vec::new();
    // Postgres numbering: scalar name -> $N (first-appearance order); an
    // expanding list occupies $s..$s+len-1 and re-renders the same numbers
    // on later occurrences. The bind vec is pushed in number order, so its
    // position IS the number.
    let mut scalar_num: HashMap<&str, usize> = HashMap::new();
    let mut list_span: HashMap<&str, (usize, usize)> = HashMap::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':'
            && bytes
                .get(i + 1)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let name = &sql[start..j];
            let val = val_of(params, name);
            match val {
                Val::Texts(items) => {
                    if items.is_empty() {
                        // The callers guard empty lists; IN (NULL) is the
                        // never-true rendering if one slips through.
                        out.push_str("(NULL)");
                    } else if pg {
                        let span = *list_span.entry(name).or_insert_with(|| {
                            let first = binds.len() + 1;
                            for it in items {
                                binds.push(Val::Text(Some(it.clone())));
                            }
                            (first, items.len())
                        });
                        let nums: Vec<String> = (span.0..span.0 + span.1)
                            .map(|x| {
                                let mut s = String::new();
                                s.push('$');
                                s.push_str(&x.to_string());
                                s
                            })
                            .collect();
                        out.push('(');
                        out.push_str(&nums.join(", "));
                        out.push(')');
                    } else {
                        out.push('(');
                        for (idx, it) in items.iter().enumerate() {
                            if idx > 0 {
                                out.push_str(", ");
                            }
                            out.push('?');
                            binds.push(Val::Text(Some(it.clone())));
                        }
                        out.push(')');
                    }
                }
                _ => {
                    if pg {
                        let num = match scalar_num.get(name) {
                            Some(n) => *n,
                            None => {
                                let num = binds.len() + 1;
                                scalar_num.insert(name, num);
                                binds.push(val.clone());
                                num
                            }
                        };
                        out.push('$');
                        out.push_str(&num.to_string());
                    } else {
                        out.push('?');
                        binds.push(val.clone());
                    }
                }
            }
            i = j;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    (out, binds)
}

macro_rules! bind_all {
    ($query:expr, $binds:expr) => {{
        let mut q = $query;
        for b in $binds {
            q = match b {
                Val::Text(s) => q.bind(s),
                Val::Real(f) => q.bind(f),
                Val::Int(i) => q.bind(i),
                Val::Texts(_) => unreachable!("expanding lists are resolved at translate time"),
            };
        }
        q
    }};
}

/// The engine: SQLite pool or Postgres pool. Clone is cheap (both pools are
/// reference-counted), mirroring SQLAlchemy's shareable AsyncEngine.
#[derive(Debug, Clone)]
pub enum LogDb {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

impl LogDb {
    pub fn sqlite(pool: SqlitePool) -> Self {
        LogDb::Sqlite(pool)
    }

    pub fn postgres(pool: PgPool) -> Self {
        LogDb::Postgres(pool)
    }

    pub fn is_pg(&self) -> bool {
        matches!(self, LogDb::Postgres(_))
    }

    pub async fn begin(&self) -> Result<LogTx, sqlx::Error> {
        Ok(match self {
            LogDb::Sqlite(p) => LogTx::Sqlite(p.begin().await?),
            LogDb::Postgres(p) => LogTx::Postgres(p.begin().await?),
        })
    }

    pub async fn execute(&self, sql: &str, params: &[(&str, Val)]) -> Result<u64, sqlx::Error> {
        match self {
            LogDb::Sqlite(p) => {
                let (sql, binds) = translate_named(sql, false, params);
                let q = bind_all!(sqlx::query::<sqlx::Sqlite>(&sql), binds);
                Ok(q.execute(p).await?.rows_affected())
            }
            LogDb::Postgres(p) => {
                let (sql, binds) = translate_named(sql, true, params);
                let q = bind_all!(sqlx::query::<sqlx::Postgres>(&sql), binds);
                Ok(q.execute(p).await?.rows_affected())
            }
        }
    }

    pub async fn fetch_optional(
        &self,
        sql: &str,
        params: &[(&str, Val)],
    ) -> Result<Option<LogRow>, sqlx::Error> {
        match self {
            LogDb::Sqlite(p) => {
                let (sql, binds) = translate_named(sql, false, params);
                let q = bind_all!(sqlx::query::<sqlx::Sqlite>(&sql), binds);
                Ok(q.fetch_optional(p).await?.map(LogRow::Sqlite))
            }
            LogDb::Postgres(p) => {
                let (sql, binds) = translate_named(sql, true, params);
                let q = bind_all!(sqlx::query::<sqlx::Postgres>(&sql), binds);
                Ok(q.fetch_optional(p).await?.map(LogRow::Postgres))
            }
        }
    }

    pub async fn fetch_all(
        &self,
        sql: &str,
        params: &[(&str, Val)],
    ) -> Result<Vec<LogRow>, sqlx::Error> {
        match self {
            LogDb::Sqlite(p) => {
                let (sql, binds) = translate_named(sql, false, params);
                let q = bind_all!(sqlx::query::<sqlx::Sqlite>(&sql), binds);
                Ok(q.fetch_all(p)
                    .await?
                    .into_iter()
                    .map(LogRow::Sqlite)
                    .collect())
            }
            LogDb::Postgres(p) => {
                let (sql, binds) = translate_named(sql, true, params);
                let q = bind_all!(sqlx::query::<sqlx::Postgres>(&sql), binds);
                Ok(q.fetch_all(p)
                    .await?
                    .into_iter()
                    .map(LogRow::Postgres)
                    .collect())
            }
        }
    }
}

/// One open transaction — the port of 'async with self.engine.begin()'.
pub enum LogTx {
    Sqlite(sqlx::Transaction<'static, sqlx::Sqlite>),
    Postgres(sqlx::Transaction<'static, sqlx::Postgres>),
}

impl LogTx {
    pub async fn execute(&mut self, sql: &str, params: &[(&str, Val)]) -> Result<u64, sqlx::Error> {
        match self {
            LogTx::Sqlite(tx) => {
                let (sql, binds) = translate_named(sql, false, params);
                let q = bind_all!(sqlx::query::<sqlx::Sqlite>(&sql), binds);
                Ok(q.execute(&mut **tx).await?.rows_affected())
            }
            LogTx::Postgres(tx) => {
                let (sql, binds) = translate_named(sql, true, params);
                let q = bind_all!(sqlx::query::<sqlx::Postgres>(&sql), binds);
                Ok(q.execute(&mut **tx).await?.rows_affected())
            }
        }
    }

    pub async fn fetch_all(
        &mut self,
        sql: &str,
        params: &[(&str, Val)],
    ) -> Result<Vec<LogRow>, sqlx::Error> {
        match self {
            LogTx::Sqlite(tx) => {
                let (sql, binds) = translate_named(sql, false, params);
                let q = bind_all!(sqlx::query::<sqlx::Sqlite>(&sql), binds);
                Ok(q.fetch_all(&mut **tx)
                    .await?
                    .into_iter()
                    .map(LogRow::Sqlite)
                    .collect())
            }
            LogTx::Postgres(tx) => {
                let (sql, binds) = translate_named(sql, true, params);
                let q = bind_all!(sqlx::query::<sqlx::Postgres>(&sql), binds);
                Ok(q.fetch_all(&mut **tx)
                    .await?
                    .into_iter()
                    .map(LogRow::Postgres)
                    .collect())
            }
        }
    }

    pub async fn commit(self) -> Result<(), sqlx::Error> {
        match self {
            LogTx::Sqlite(t) => t.commit().await,
            LogTx::Postgres(t) => t.commit().await,
        }
    }
}

/// A fetched row, dialect-neutral — the port of SQLAlchemy's positional
/// 'row[i]' access.
pub enum LogRow {
    Sqlite(SqliteRow),
    Postgres(PgRow),
}

impl LogRow {
    pub fn text(&self, i: usize) -> Result<String, sqlx::Error> {
        match self {
            LogRow::Sqlite(r) => r.try_get(i),
            LogRow::Postgres(r) => r.try_get(i),
        }
    }

    pub fn opt_text(&self, i: usize) -> Result<Option<String>, sqlx::Error> {
        match self {
            LogRow::Sqlite(r) => r.try_get(i),
            LogRow::Postgres(r) => r.try_get(i),
        }
    }

    pub fn real(&self, i: usize) -> Result<f64, sqlx::Error> {
        self.opt_num(i)?.ok_or_else(|| sqlx::Error::ColumnDecode {
            index: i.to_string(),
            source: "expected a numeric value".into(),
        })
    }

    /// Every numeric read goes through `opt_num`: SQLite is dynamically
    /// typed, so `SUM(cost)` over rows whose cost is an INTEGER comes back as
    /// INTEGER even though the column is REAL. Python's sqlite3 returns that
    /// int and the arithmetic coerces it silently; a strict `f64` decode
    /// would fail the whole query instead.
    pub fn opt_real(&self, i: usize) -> Result<Option<f64>, sqlx::Error> {
        self.opt_num(i)
    }

    pub fn int(&self, i: usize) -> Result<i64, sqlx::Error> {
        self.opt_num(i)?
            .map(|v| v as i64)
            .ok_or_else(|| sqlx::Error::ColumnDecode {
                index: i.to_string(),
                source: "expected a numeric value".into(),
            })
    }

    pub fn opt_int(&self, i: usize) -> Result<Option<i64>, sqlx::Error> {
        Ok(self.opt_num(i)?.map(|v| v as i64))
    }

    /// Read a numeric column as f64 whatever storage class it landed in
    /// (SQLite's dynamic typing; SUM() over INTEGERs stays INTEGER).
    ///
    /// Postgres adds a second axis: its integers come in three widths and
    /// these schemas use the narrow ones (`SERIAL`/`INTEGER` are INT4, while
    /// `tok_in` and friends are read as `i64`/INT8), so an INT8-only decode
    /// fails the whole query with `mismatched types; Rust type Option<i64>
    /// (as SQL type INT8) is not compatible with SQL type INT4`. Try each
    /// width, then fall through to the float arms — `SUM(tok_in)` over INT4
    /// comes back as INT8, and a REAL column arrives as FLOAT8.
    pub fn opt_num(&self, i: usize) -> Result<Option<f64>, sqlx::Error> {
        match self {
            LogRow::Sqlite(r) => match r.try_get::<Option<i64>, _>(i) {
                Ok(v) => Ok(v.map(|x| x as f64)),
                Err(_) => r.try_get::<Option<f64>, _>(i),
            },
            LogRow::Postgres(r) => {
                if let Ok(v) = r.try_get::<Option<i64>, _>(i) {
                    return Ok(v.map(|x| x as f64)); // INT8, and every SUM/COUNT
                }
                if let Ok(v) = r.try_get::<Option<i32>, _>(i) {
                    return Ok(v.map(f64::from)); // INT4 (SERIAL / INTEGER)
                }
                if let Ok(v) = r.try_get::<Option<i16>, _>(i) {
                    return Ok(v.map(f64::from)); // INT2 (SMALLINT)
                }
                match r.try_get::<Option<f64>, _>(i) {
                    Ok(v) => Ok(v), // DOUBLE PRECISION
                    Err(e) => match r.try_get::<Option<f32>, _>(i) {
                        Ok(v) => Ok(v.map(f64::from)), // REAL (FLOAT4)
                        Err(_) => Err(e),
                    },
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// DDL — shared between SQLite and Postgres; only the auto-increment syntax
// differs, resolved at startup (verbatim from the Python).
// ---------------------------------------------------------------------------

pub const REQUEST_DDL_SQLITE: &str = r#"
CREATE TABLE IF NOT EXISTS request_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts REAL NOT NULL,
  request_id TEXT DEFAULT '',
  surface TEXT DEFAULT '',
  key_alias TEXT DEFAULT '',
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  provider_key_label TEXT DEFAULT '',
  status INTEGER DEFAULT 200,
  error_code TEXT DEFAULT '',
  error_message TEXT DEFAULT '',
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  usage_estimated INTEGER DEFAULT 0,
  tps REAL DEFAULT 0,
  ttft_ms REAL DEFAULT 0,
  latency_ms REAL DEFAULT 0,
  cost REAL DEFAULT 0,
  was_stream INTEGER DEFAULT 0,
  cache_hit INTEGER DEFAULT 0,
  cache_savings REAL DEFAULT 0,
  response_cache_hit INTEGER DEFAULT 0,
  attempts TEXT DEFAULT '[]',
  translation_warnings TEXT DEFAULT '[]',
  request_body TEXT,
  response_body TEXT
);
"#;

pub const REQUEST_DDL_PG: &str = r#"
CREATE TABLE IF NOT EXISTS request_logs (
  id SERIAL PRIMARY KEY,
  ts DOUBLE PRECISION NOT NULL,
  request_id TEXT DEFAULT '',
  surface TEXT DEFAULT '',
  key_alias TEXT DEFAULT '',
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  provider_key_label TEXT DEFAULT '',
  status INTEGER DEFAULT 200,
  error_code TEXT DEFAULT '',
  error_message TEXT DEFAULT '',
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  usage_estimated INTEGER DEFAULT 0,
  tps DOUBLE PRECISION DEFAULT 0,
  ttft_ms DOUBLE PRECISION DEFAULT 0,
  latency_ms DOUBLE PRECISION DEFAULT 0,
  cost DOUBLE PRECISION DEFAULT 0,
  was_stream INTEGER DEFAULT 0,
  cache_hit INTEGER DEFAULT 0,
  cache_savings DOUBLE PRECISION DEFAULT 0,
  response_cache_hit INTEGER DEFAULT 0,
  attempts TEXT DEFAULT '[]',
  translation_warnings TEXT DEFAULT '[]',
  request_body TEXT,
  response_body TEXT
);
"#;

pub const AUDIT_DDL_SQLITE: &str = r#"
CREATE TABLE IF NOT EXISTS audit_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts REAL NOT NULL,
  actor TEXT DEFAULT '',
  action TEXT DEFAULT '',
  target TEXT DEFAULT '',
  diff TEXT DEFAULT '{}'
);
"#;

pub const AUDIT_DDL_PG: &str = r#"
CREATE TABLE IF NOT EXISTS audit_logs (
  id SERIAL PRIMARY KEY,
  ts DOUBLE PRECISION NOT NULL,
  actor TEXT DEFAULT '',
  action TEXT DEFAULT '',
  target TEXT DEFAULT '',
  diff TEXT DEFAULT '{}'
);
"#;

pub const SWEEP_LOCK_DDL_SQLITE: &str = r#"
CREATE TABLE IF NOT EXISTS sweep_locks (
  name TEXT PRIMARY KEY,
  ts REAL NOT NULL
);
"#;

pub const SWEEP_LOCK_DDL_PG: &str = r#"
CREATE TABLE IF NOT EXISTS sweep_locks (
  name TEXT PRIMARY KEY,
  ts DOUBLE PRECISION NOT NULL
);
"#;

/// A lock row older than this is treated as abandoned — its holder died
/// without releasing it — and is reclaimed. A sweep is short, so a live
/// holder never has a row this old.
pub const STALE_LOCK_S: f64 = 300.0;

pub const ROLLUP_DDL_SQLITE: &str = r#"
CREATE TABLE IF NOT EXISTS request_rollups (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  bucket_ts REAL NOT NULL,
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  serving_model TEXT DEFAULT '',
  requests INTEGER DEFAULT 0,
  errors INTEGER DEFAULT 0,
  estimated_requests INTEGER DEFAULT 0,
  cache_hits INTEGER DEFAULT 0,
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  cost REAL DEFAULT 0,
  cache_savings REAL DEFAULT 0,
  tps_sum REAL DEFAULT 0,
  tps_count INTEGER DEFAULT 0,
  tps_p95 REAL DEFAULT 0,
  ttft_p95_ms REAL DEFAULT 0,
  latency_p95_ms REAL DEFAULT 0,
  p95_hist TEXT DEFAULT '',
  unpriced_requests INTEGER DEFAULT 0,
  unpriced_tok_in INTEGER DEFAULT 0,
  unpriced_tok_cached INTEGER DEFAULT 0,
  unpriced_tok_cache_creation INTEGER DEFAULT 0,
  unpriced_tok_out INTEGER DEFAULT 0
);
"#;

pub const ROLLUP_DDL_PG: &str = r#"
CREATE TABLE IF NOT EXISTS request_rollups (
  id SERIAL PRIMARY KEY,
  bucket_ts DOUBLE PRECISION NOT NULL,
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  serving_model TEXT DEFAULT '',
  requests INTEGER DEFAULT 0,
  errors INTEGER DEFAULT 0,
  estimated_requests INTEGER DEFAULT 0,
  cache_hits INTEGER DEFAULT 0,
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  cost DOUBLE PRECISION DEFAULT 0,
  cache_savings DOUBLE PRECISION DEFAULT 0,
  tps_sum DOUBLE PRECISION DEFAULT 0,
  tps_count INTEGER DEFAULT 0,
  tps_p95 DOUBLE PRECISION DEFAULT 0,
  ttft_p95_ms DOUBLE PRECISION DEFAULT 0,
  latency_p95_ms DOUBLE PRECISION DEFAULT 0,
  p95_hist TEXT DEFAULT '',
  unpriced_requests INTEGER DEFAULT 0,
  unpriced_tok_in INTEGER DEFAULT 0,
  unpriced_tok_cached INTEGER DEFAULT 0,
  unpriced_tok_cache_creation INTEGER DEFAULT 0,
  unpriced_tok_out INTEGER DEFAULT 0
);
"#;

/// Columns written per rollup row. The unique index over the five leading
/// columns makes the upsert idempotent; serving_model (the deployment's
/// model id, the tail of '<group>/<model_id>') lets retroactive pricing
/// still find these rows after the raw ones are gone.
pub const ROLLUP_KEY_COLS: &[&str] = &[
    "bucket_ts",
    "key_id",
    "model_group",
    "provider",
    "serving_model",
];

pub const ROLLUP_ADDITIVE: &[&str] = &[
    "requests",
    "errors",
    "estimated_requests",
    "cache_hits",
    "tok_in",
    "tok_cached",
    "tok_cache_creation",
    "tok_reasoning",
    "tok_out",
    "cost",
    "cache_savings",
    "tps_sum",
    "tps_count",
    "unpriced_requests",
    "unpriced_tok_in",
    "unpriced_tok_cached",
    "unpriced_tok_cache_creation",
    "unpriced_tok_out",
];

/// The distributions a rollup bucket carries, keyed by the histogram's
/// series name (each MUST be a real column on request_logs — that is where
/// the samples come from). p95_hist stores all of them as one JSON object,
/// so the schema grows by a single column rather than one per metric, and
/// the legacy scalar columns below are still written (cheaply) for readers
/// on an un-migrated database.
pub const HIST_SERIES: &[&str] = &["tps", "ttft_ms", "latency_ms"];

/// Legacy scalar column per series, same order — kept in lockstep with
/// [HIST_SERIES].
pub const LEGACY_P95_COLS: &[&str] = &["tps_p95", "ttft_p95_ms", "latency_p95_ms"];

/// The full rollup insert column list: key + additive + legacy + p95_hist.
pub const ROLLUP_COLS: &[&str] = &[
    "bucket_ts",
    "key_id",
    "model_group",
    "provider",
    "serving_model",
    "requests",
    "errors",
    "estimated_requests",
    "cache_hits",
    "tok_in",
    "tok_cached",
    "tok_cache_creation",
    "tok_reasoning",
    "tok_out",
    "cost",
    "cache_savings",
    "tps_sum",
    "tps_count",
    "tps_p95",
    "ttft_p95_ms",
    "latency_p95_ms",
    "p95_hist",
    "unpriced_requests",
    "unpriced_tok_in",
    "unpriced_tok_cached",
    "unpriced_tok_cache_creation",
    "unpriced_tok_out",
];

/// Columns added to request_rollups after its first release; an existing
/// table is widened in place by the startup migration BEFORE the unique
/// index is recreated (the index covers serving_model, so a database
/// created by the earlier four-dimension version would otherwise die at
/// startup).
pub const ROLLUP_MIGRATE_COLUMNS: &[(&str, &str)] = &[
    ("serving_model", "TEXT DEFAULT ''"),
    ("unpriced_requests", "INTEGER DEFAULT 0"),
    ("unpriced_tok_in", "INTEGER DEFAULT 0"),
    ("unpriced_tok_cached", "INTEGER DEFAULT 0"),
    ("unpriced_tok_cache_creation", "INTEGER DEFAULT 0"),
    ("unpriced_tok_out", "INTEGER DEFAULT 0"),
    ("p95_hist", "TEXT DEFAULT ''"),
];

/// _COLS — the write/read column list for request_logs.
pub const COLS: &[&str] = &[
    "ts",
    "request_id",
    "surface",
    "key_alias",
    "key_id",
    "model_group",
    "provider",
    "provider_key_label",
    "status",
    "error_code",
    "error_message",
    "tok_in",
    "tok_cached",
    "tok_cache_creation",
    "tok_reasoning",
    "tok_out",
    "usage_estimated",
    "tps",
    "ttft_ms",
    "latency_ms",
    "cost",
    "was_stream",
    "cache_hit",
    "cache_savings",
    "response_cache_hit",
    "attempts",
    "translation_warnings",
    "request_body",
    "response_body",
];

// ---------------------------------------------------------------------------
// model-tail matching + histogram payload helpers
// ---------------------------------------------------------------------------

/// Port of _slash_tails — every suffix of value that starts at a '/'
/// boundary, plus the whole. Segments are never split mid-path, which is
/// what keeps 'vendor/ox-alpha' from matching 'stealth/ox-alpha'.
pub fn slash_tails(value: &str) -> Vec<String> {
    let parts: Vec<&str> = value.split('/').collect();
    (0..parts.len()).map(|i| parts[i..].join("/")).collect()
}

/// Port of _shares_model_tail — true when a and b name the same model under
/// a shared slash-tail, in EITHER direction: the key may be shorter than
/// the id (a bare price for a provider-prefixed row) or longer (the
/// gateway's own provider-prefixed pricing key).
pub fn shares_model_tail(a: &str, b: &str) -> bool {
    slash_tails(b).iter().any(|t| t == a) || slash_tails(a).iter().any(|t| t == b)
}

fn hist_payload(series: &HashMap<String, Hist>) -> String {
    let mut m = Map::new();
    for (name, h) in series {
        if !h.is_empty() {
            m.insert(name.clone(), Value::String(hist::encode(h)));
        }
    }
    serde_json::to_string(&m).expect("histogram payload serializes")
}

/// Port of encode_hists — merge series with a previously stored existing
/// set, then encode. The merge is the whole point: an upsert that overwrote
/// p95_hist would drop every sample an earlier sweep had already rolled
/// into the same bucket.
pub fn encode_hists(
    series: &HashMap<String, Hist>,
    existing: Option<&HashMap<String, Hist>>,
) -> String {
    let mut merged: HashMap<String, Hist> = HashMap::new();
    for name in HIST_SERIES {
        let mut parts: Vec<Hist> = vec![series.get(*name).cloned().unwrap_or_default()];
        if let Some(ex) = existing {
            if let Some(h) = ex.get(*name) {
                parts.push(h.clone());
            }
        }
        merged.insert((*name).to_string(), hist::merge(&parts));
    }
    hist_payload(&merged)
}

/// Port of _decode_hists — tolerant by design: a blank column (a row
/// written before the histogram existed) or a garbled value yields empty
/// series, and the reader falls back to the legacy scalar columns.
pub fn decode_hists(text: Option<&str>) -> HashMap<String, Hist> {
    let mut out: HashMap<String, Hist> = HashMap::new();
    let Some(t) = text else { return out };
    if t.is_empty() {
        return out;
    }
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(t) else {
        return out;
    };
    for name in HIST_SERIES {
        if let Some(Value::String(enc)) = raw.get(*name) {
            if !enc.is_empty() {
                let h = hist::decode(Some(enc));
                if !h.is_empty() {
                    out.insert((*name).to_string(), h);
                }
            }
        }
    }
    out
}

/// Port of hist_percentile — true p95 of a raw sample list; feeds the
/// legacy scalar *_p95 columns.
///
/// Parity note: at the rollup call site the Python passes the histogram
/// DICT, and list(dict) yields the BIN KEYS — so the legacy columns hold a
/// percentile over bin indices, not over samples. The histogram column is
/// authoritative; the port reproduces this exactly (candidate AUDIT.md
/// entry against the Python).
pub fn hist_percentile(values: &[f64]) -> f64 {
    hist::percentile_with_samples(values, None)
}

/// Port of merge_percentile — p95 over raw samples plus a rolled-up
/// bucket's histogram. The raw samples stay EXACT (only the rolled-up
/// counts are approximated by their bin midpoints), so a window that is
/// entirely raw reports the true percentile.
pub fn merge_percentile(samples: &[f64], series_hist: Option<&Hist>) -> f64 {
    hist::percentile_with_samples(samples, series_hist)
}

// ---------------------------------------------------------------------------
// DBSink
// ---------------------------------------------------------------------------

const CACHE_TTL: f64 = 5.0;
const CACHE_MAX_ENTRIES: usize = 4096;

/// A cached query result. The Python caches the dicts/lists themselves; the
/// two shapes live in one enum so the single map key space matches the
/// Python's tuple keys.
#[derive(Clone)]
enum CacheVal {
    Rows(Vec<Map<String, Value>>),
    One(Map<String, Value>),
}

/// The Python's ValueError on an unsupported timeseries metric — the one
/// non-database error this module can raise (surfaced as a 400 by the
/// Python app, SinkError::UnsupportedMetric here).
#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("unsupported metric {0:?}")]
    UnsupportedMetric(String),
}

/// The scoped price card reprice_unpriced_history prices a row with —
/// rate_for(provider) returns the provider's effective entry.
#[derive(Debug, Clone)]
pub struct RateEntry {
    pub input_cost_per_token: f64,
    pub output_cost_per_token: f64,
    pub cache_read_input_cost_per_token: Option<f64>,
    pub cache_creation_input_cost_per_token: Option<f64>,
}

/// The rollup grouping key: (hour bucket, key_id, model_group, provider,
/// serving model id).
type RollupKey = (i64, String, String, String, String);

/// Port of DBSink — batched request-log + audit persistence with a
/// short-TTL read cache and a cross-process retention lock.
pub struct DBSink {
    db: LogDb,
    is_pg: bool,
    query_cache: Mutex<HashMap<String, (CacheVal, Instant, u64)>>,
    dirty: AtomicBool,
}

impl DBSink {
    pub fn new(db: LogDb) -> Self {
        let is_pg = db.is_pg();
        // True at startup: a restart may inherit prunable rows.
        DBSink {
            db,
            is_pg,
            query_cache: Mutex::new(HashMap::new()),
            dirty: AtomicBool::new(true),
        }
    }

    /// The engine, for callers that share it (the server keeps one pool).
    pub fn db(&self) -> &LogDb {
        &self.db
    }

    /// Re-armed by every write to the log tables, cleared by a successful
    /// retention pass. An idle sink lets LogRetention skip the whole sweep
    /// (AUDIT #604).
    pub fn dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    pub fn set_dirty(&self, v: bool) {
        self.dirty.store(v, Ordering::Relaxed);
    }

    // -- read cache ----------------------------------------------------------

    fn cache_get(&self, key: &str) -> Option<CacheVal> {
        let mut cache = self.query_cache.lock();
        match cache.get(key) {
            Some((v, ts, _)) if ts.elapsed().as_secs_f64() < CACHE_TTL => Some(v.clone()),
            Some(_) => {
                // Expired — evict so the map can't grow without bound.
                cache.remove(key);
                None
            }
            None => None,
        }
    }

    fn cache_put(&self, key: String, v: CacheVal) {
        let mut cache = self.query_cache.lock();
        if cache.len() >= CACHE_MAX_ENTRIES {
            // Two-phase sweep, same shape as AuthService: expired entries
            // first, then the oldest-written half if everything is fresh
            // (the seq tag carries the Python dict's insertion order).
            cache.retain(|_, (_, ts, _)| ts.elapsed().as_secs_f64() < CACHE_TTL);
            if cache.len() >= CACHE_MAX_ENTRIES {
                let mut seqs: Vec<u64> = cache.values().map(|(_, _, s)| *s).collect();
                seqs.sort_unstable();
                let cutoff = seqs[seqs.len() / 2];
                cache.retain(|_, (_, _, s)| *s > cutoff);
            }
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        cache.insert(key, (v, Instant::now(), seq));
    }

    /// Drop all cached query results — called by both write paths so a row
    /// is never hidden from the next read by the TTL window.
    pub fn invalidate_cache(&self) {
        self.query_cache.lock().clear();
    }

    // -- lifecycle / migration ------------------------------------------------

    /// Port of startup — DDL for the four tables + the additive migration,
    /// in one transaction like the Python's engine.begin() block.
    pub async fn startup(&self) -> Result<(), sqlx::Error> {
        let request_ddl = if self.is_pg {
            REQUEST_DDL_PG
        } else {
            REQUEST_DDL_SQLITE
        };
        let audit_ddl = if self.is_pg {
            AUDIT_DDL_PG
        } else {
            AUDIT_DDL_SQLITE
        };
        let rollup_ddl = if self.is_pg {
            ROLLUP_DDL_PG
        } else {
            ROLLUP_DDL_SQLITE
        };
        let sweep_ddl = if self.is_pg {
            SWEEP_LOCK_DDL_PG
        } else {
            SWEEP_LOCK_DDL_SQLITE
        };
        let mut tx = self.db.begin().await?;
        tx.execute(request_ddl, &[]).await?;
        tx.execute(audit_ddl, &[]).await?;
        tx.execute(rollup_ddl, &[]).await?;
        tx.execute(sweep_ddl, &[]).await?;
        migrate(&mut tx, self.is_pg).await?;
        tx.commit().await?;
        Ok(())
    }

    // -- sweep lock ------------------------------------------------------------

    /// Port of acquire_sweep_lock — the cross-process retention lock as a
    /// row in sweep_locks (AUDIT #354: two processes on one database each
    /// rolled the same rows up and double-counted). A crashed holder leaves
    /// a stale row, reclaimed by its age here. The insert is conditional,
    /// so exactly one process wins.
    pub async fn acquire_sweep_lock(&self, name: &str, ttl_s: f64) -> Result<bool, sqlx::Error> {
        let now = now_epoch_s();
        let mut tx = self.db.begin().await?;
        // Reclaim a stale lock first: the holder died without releasing.
        tx.execute(
            "DELETE FROM sweep_locks WHERE name = :n AND ts < :cutoff",
            &[("n", Val::text(name)), ("cutoff", Val::real(now - ttl_s))],
        )
        .await?;
        // (The Python has an identical if/else here — one statement.)
        let n = tx
            .execute(
                "INSERT INTO sweep_locks (name, ts) VALUES (:n, :ts) ON CONFLICT (name) DO NOTHING",
                &[("n", Val::text(name)), ("ts", Val::real(now))],
            )
            .await?;
        tx.commit().await?;
        Ok(n > 0)
    }

    /// Release the retention lock (delete the row).
    pub async fn release_sweep_lock(&self, name: &str) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "DELETE FROM sweep_locks WHERE name = :n",
                &[("n", Val::text(name))],
            )
            .await
            .map(|_| ())
    }

    // -- retention: request_logs -------------------------------------------------

    /// Port of prune_old_requests — roll old rows into request_rollups,
    /// then delete them. retention_days <= 0 keeps everything.
    pub async fn prune_old_requests(&self, retention_days: i64) -> Result<i64, sqlx::Error> {
        if retention_days <= 0 {
            return Ok(0);
        }
        let cutoff = now_epoch_s() - retention_days as f64 * 86400.0;
        self.rollup_and_prune(cutoff, None).await
    }

    /// Port of rollup_and_prune — aggregate request_logs rows in the doomed
    /// set, then delete them, in ONE transaction (a crash between the two
    /// must neither lose rows nor double-count them on the next run).
    ///
    /// cutoff_id = None is the age path (ts < cutoff_ts); cutoff_id set is
    /// the row-count cap path, where the boundary row is the OLDEST row to
    /// KEEP, so the doomed set is 'ts < cutoff_ts OR (ts = cutoff_ts AND
    /// id < cutoff_id)' — the id tiebreak is what makes the cap exact when
    /// rows share a timestamp.
    pub async fn rollup_and_prune(
        &self,
        cutoff_ts: f64,
        cutoff_id: Option<i64>,
    ) -> Result<i64, sqlx::Error> {
        let bucket_s: i64 = 3600;
        let batch: i64 = 2000;
        let mut last_id: i64 = -1;
        let (doomed_where, doomed): (&str, Vec<(&str, Val)>) = match cutoff_id {
            None => ("ts < :cutoff", vec![("cutoff", Val::real(cutoff_ts))]),
            Some(cid) => (
                "ts < :cutoff OR (ts = :cutoff AND id < :cut_id)",
                vec![("cutoff", Val::real(cutoff_ts)), ("cut_id", Val::int(cid))],
            ),
        };
        #[derive(Default)]
        struct Acc {
            requests: i64,
            errors: i64,
            estimated_requests: i64,
            cache_hits: i64,
            tok_in: i64,
            tok_cached: i64,
            tok_cache_creation: i64,
            tok_reasoning: i64,
            tok_out: i64,
            cost: f64,
            cache_savings: f64,
            tps_sum: f64,
            tps_count: i64,
            unpriced_requests: i64,
            unpriced_tok_in: i64,
            unpriced_tok_cached: i64,
            unpriced_tok_cache_creation: i64,
            unpriced_tok_out: i64,
        }
        let mut groups: HashMap<RollupKey, Acc> = HashMap::new();
        let mut hists: HashMap<RollupKey, HashMap<String, Hist>> = HashMap::new();
        let mut tx = self.db.begin().await?;
        // Keyset pagination: immune to offset drift, bounded memory.
        loop {
            let mut params = doomed.clone();
            params.push(("last", Val::int(last_id)));
            params.push(("b", Val::int(batch)));
            let rows = tx
                .fetch_all(
                    &("SELECT id, ts, key_id, model_group, provider, status, error_code, \
                     attempts, tok_in, tok_cached, tok_cache_creation, tok_reasoning, \
                     tok_out, cost, cache_savings, cache_hit, usage_estimated, tps, \
                     ttft_ms, latency_ms FROM request_logs \
                     WHERE ("
                        .to_string()
                        + doomed_where
                        + ") AND id > :last ORDER BY id LIMIT :b"),
                    &params,
                )
                .await?;
            if rows.is_empty() {
                break;
            }
            last_id = rows[rows.len() - 1].opt_int(0)?.unwrap_or(0);
            for r in &rows {
                let ts = r.opt_real(1)?.unwrap_or(0.0);
                let key_id = r.opt_text(2)?.unwrap_or_default();
                let model_group = r.opt_text(3)?.unwrap_or_default();
                let provider = r.opt_text(4)?.unwrap_or_default();
                let status = r.opt_int(5)?.unwrap_or(0);
                let error_code = r.opt_text(6)?.unwrap_or_default();
                let attempts = r.opt_text(7)?;
                let tok_in = r.opt_int(8)?.unwrap_or(0);
                let tok_cached = r.opt_int(9)?.unwrap_or(0);
                let tok_cc = r.opt_int(10)?.unwrap_or(0);
                let tok_reasoning = r.opt_int(11)?.unwrap_or(0);
                let tok_out = r.opt_int(12)?.unwrap_or(0);
                let cost = r.opt_real(13)?.unwrap_or(0.0);
                let cache_savings = r.opt_real(14)?.unwrap_or(0.0);
                let cache_hit = r.opt_int(15)?.unwrap_or(0) != 0;
                let usage_estimated = r.opt_int(16)?.unwrap_or(0) != 0;
                let tps = r.opt_real(17)?.unwrap_or(0.0);
                let ttft = r.opt_real(18)?.unwrap_or(0.0);
                let latency = r.opt_real(19)?.unwrap_or(0.0);

                let serving = serving_attempt(attempts.as_deref(), None).unwrap_or_default();
                let model_id = model_id_from_attempt(&serving, Some(&model_group));
                let k: RollupKey = (
                    ((ts / bucket_s as f64).floor() as i64) * bucket_s,
                    key_id,
                    model_group,
                    provider,
                    model_id,
                );
                let acc = groups.entry(k.clone()).or_default();
                acc.requests += 1;
                if status >= 400 || !error_code.is_empty() {
                    acc.errors += 1;
                }
                if usage_estimated {
                    acc.estimated_requests += 1;
                }
                if cache_hit || tok_cached > 0 {
                    acc.cache_hits += 1;
                }
                acc.tok_in += tok_in;
                acc.tok_cached += tok_cached;
                acc.tok_cache_creation += tok_cc;
                acc.tok_reasoning += tok_reasoning;
                acc.tok_out += tok_out;
                acc.cost += cost;
                acc.cache_savings += cache_savings;
                if tps != 0.0 {
                    acc.tps_sum += tps;
                    acc.tps_count += 1;
                }
                // Unpriced rows (cost 0) keep their token split so a price
                // added later can still be applied to this group.
                if cost == 0.0 {
                    acc.unpriced_requests += 1;
                    acc.unpriced_tok_in += tok_in;
                    acc.unpriced_tok_cached += tok_cached;
                    acc.unpriced_tok_cache_creation += tok_cc;
                    acc.unpriced_tok_out += tok_out;
                }
                let hk = hists.entry(k).or_insert_with(|| {
                    HIST_SERIES
                        .iter()
                        .map(|n| ((*n).to_string(), Hist::new()))
                        .collect()
                });
                for (name, v) in [("tps", tps), ("ttft_ms", ttft), ("latency_ms", latency)] {
                    if v != 0.0 {
                        hist::add_value(hk.get_mut(name).expect("series pre-seeded"), v);
                    }
                }
            }
        }
        if groups.is_empty() {
            return Ok(0);
        }

        // The upsert: counts add; the scalar percentiles take the new
        // bucket's value (legacy/compat only — p95_hist is authoritative
        // and is MERGED against the conflicting row's stored histogram, so
        // repeated sweeps stay idempotent).
        let existing = Self::existing_histograms(&mut tx, groups.keys().cloned().collect()).await?;
        let set_add = ROLLUP_ADDITIVE
            .iter()
            .map(|c| format!("{c} = request_rollups.{c} + excluded.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let set_pct = LEGACY_P95_COLS
            .iter()
            .map(|c| format!("{c} = excluded.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let cols = ROLLUP_COLS.join(", ");
        let placeholders = ROLLUP_COLS
            .iter()
            .map(|c| format!(":{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let upsert_sql = "INSERT INTO request_rollups (".to_string()
            + &cols
            + ") VALUES ("
            + &placeholders
            + ") ON CONFLICT(bucket_ts, key_id, model_group, provider, serving_model) \
               DO UPDATE SET "
            + &set_add
            + ", "
            + &set_pct
            + ", p95_hist = excluded.p95_hist";
        let mut payload: Vec<Vec<(&'static str, Val)>> = Vec::with_capacity(groups.len());
        for (k, acc) in &groups {
            let hk = hists.get(k).expect("hist entry per group");
            // Legacy scalars: the Python feeds list(histogram) — the BIN
            // KEYS — through hist_percentile; reproduced verbatim (the
            // histogram column is the authoritative percentile source).
            let legacy = |series: &str| -> f64 {
                let keys: Vec<f64> = hk
                    .get(series)
                    .map(|h| h.keys().map(|b| *b as f64).collect())
                    .unwrap_or_default();
                hist_percentile(&keys)
            };
            payload.push(vec![
                ("bucket_ts", Val::real(k.0 as f64)),
                ("key_id", Val::text(k.1.as_str())),
                ("model_group", Val::text(k.2.as_str())),
                ("provider", Val::text(k.3.as_str())),
                ("serving_model", Val::text(k.4.as_str())),
                ("requests", Val::int(acc.requests)),
                ("errors", Val::int(acc.errors)),
                ("estimated_requests", Val::int(acc.estimated_requests)),
                ("cache_hits", Val::int(acc.cache_hits)),
                ("tok_in", Val::int(acc.tok_in)),
                ("tok_cached", Val::int(acc.tok_cached)),
                ("tok_cache_creation", Val::int(acc.tok_cache_creation)),
                ("tok_reasoning", Val::int(acc.tok_reasoning)),
                ("tok_out", Val::int(acc.tok_out)),
                ("cost", Val::real(acc.cost)),
                ("cache_savings", Val::real(acc.cache_savings)),
                ("tps_sum", Val::real(acc.tps_sum)),
                ("tps_count", Val::int(acc.tps_count)),
                ("tps_p95", Val::real(legacy("tps"))),
                ("ttft_p95_ms", Val::real(legacy("ttft_ms"))),
                ("latency_p95_ms", Val::real(legacy("latency_ms"))),
                ("p95_hist", Val::text(encode_hists(hk, existing.get(k)))),
                ("unpriced_requests", Val::int(acc.unpriced_requests)),
                ("unpriced_tok_in", Val::int(acc.unpriced_tok_in)),
                ("unpriced_tok_cached", Val::int(acc.unpriced_tok_cached)),
                (
                    "unpriced_tok_cache_creation",
                    Val::int(acc.unpriced_tok_cache_creation),
                ),
                ("unpriced_tok_out", Val::int(acc.unpriced_tok_out)),
            ]);
        }
        for row in &payload {
            tx.execute(&upsert_sql, row).await?;
        }
        let deleted = tx
            .execute(
                &("DELETE FROM request_logs WHERE ".to_string() + doomed_where),
                &doomed,
            )
            .await?;
        tx.commit().await?;
        self.invalidate_cache();
        self.dirty.store(false, Ordering::Relaxed);
        Ok(deleted as i64)
    }

    /// Port of _existing_histograms — the stored p95_hist for each rollup
    /// key about to be upserted, chunked because one enormous OR-ed query
    /// tree overflows SQLite's expression depth.
    async fn existing_histograms(
        tx: &mut LogTx,
        keys: Vec<RollupKey>,
    ) -> Result<HashMap<RollupKey, HashMap<String, Hist>>, sqlx::Error> {
        let mut out: HashMap<RollupKey, HashMap<String, Hist>> = HashMap::new();
        const CHUNK: usize = 100;
        for chunk in keys.chunks(CHUNK) {
            if chunk.is_empty() {
                continue;
            }
            let mut clauses: Vec<String> = Vec::with_capacity(chunk.len());
            let mut owned: Vec<(String, Val)> = Vec::with_capacity(chunk.len() * 5);
            for (i, k) in chunk.iter().enumerate() {
                clauses.push(format!(
                    "(bucket_ts = :b{i} AND key_id = :k{i} AND model_group = :g{i} \
                     AND provider = :p{i} AND serving_model = :s{i})"
                ));
                owned.push((format!("b{i}"), Val::real(k.0 as f64)));
                owned.push((format!("k{i}"), Val::text(k.1.as_str())));
                owned.push((format!("g{i}"), Val::text(k.2.as_str())));
                owned.push((format!("p{i}"), Val::text(k.3.as_str())));
                owned.push((format!("s{i}"), Val::text(k.4.as_str())));
            }
            let params: Vec<(&str, Val)> =
                owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            let rows = tx
                .fetch_all(
                    &("SELECT bucket_ts, key_id, model_group, provider, serving_model, \
                       p95_hist FROM request_rollups WHERE "
                        .to_string()
                        + &clauses.join(" OR ")),
                    &params,
                )
                .await?;
            for r in rows {
                let decoded = decode_hists(r.opt_text(5)?.as_deref());
                if decoded.is_empty() {
                    continue;
                }
                let key = (
                    r.opt_real(0)?.unwrap_or(0.0).floor() as i64,
                    r.opt_text(1)?.unwrap_or_default(),
                    r.opt_text(2)?.unwrap_or_default(),
                    r.opt_text(3)?.unwrap_or_default(),
                    r.opt_text(4)?.unwrap_or_default(),
                );
                out.insert(key, decoded);
            }
        }
        Ok(out)
    }

    /// Port of enforce_log_cap — keep at most max_rows raw rows, rolling
    /// the rest up first. The boundary is the oldest row to KEEP, and BOTH
    /// its ts and id go to rollup_and_prune so the selection and the delete
    /// share one key (the id tiebreak makes the cap exact when rows share
    /// a timestamp).
    pub async fn enforce_log_cap(&self, max_rows: i64) -> Result<i64, sqlx::Error> {
        if max_rows <= 0 {
            return Ok(0);
        }
        let row = self
            .db
            .fetch_optional("SELECT COUNT(*) FROM request_logs", &[])
            .await?
            .expect("COUNT(*) always returns a row");
        let total = row.opt_int(0)?.unwrap_or(0);
        if total <= max_rows {
            return Ok(0);
        }
        let boundary = self
            .db
            .fetch_optional(
                "SELECT ts, id FROM request_logs ORDER BY ts DESC, id DESC LIMIT 1 OFFSET :off",
                &[("off", Val::int(max_rows - 1))],
            )
            .await?;
        let Some(b) = boundary else { return Ok(0) };
        let cutoff_ts = b.opt_real(0)?.unwrap_or(0.0);
        let cutoff_id = b.opt_int(1)?.unwrap_or(0);
        self.rollup_and_prune(cutoff_ts, Some(cutoff_id)).await
    }

    // -- writes ------------------------------------------------------------------

    /// Port of write_requests — one batched INSERT; a single bad row falls
    /// back to row-at-a-time so only the offending row is lost (good rows
    /// still reach the DB; the original error is re-raised only when
    /// NOTHING was written).
    pub async fn write_requests(&self, batch: &[LogEvent]) -> Result<(), sqlx::Error> {
        if batch.is_empty() {
            return Ok(());
        }
        let cols = COLS.join(", ");
        let vals = COLS
            .iter()
            .map(|c| format!(":{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = "INSERT INTO request_logs (".to_string() + &cols + ") VALUES (" + &vals + ")";
        let rows: Vec<Vec<(&'static str, Val)>> = batch.iter().map(log_event_row).collect();
        let attempt: Result<(), sqlx::Error> = async {
            let mut tx = self.db.begin().await?;
            for row in &rows {
                tx.execute(&sql, row).await?;
            }
            tx.commit().await
        }
        .await;
        if let Err(e) = attempt {
            let written = self.write_requests_rowwise(&sql, &rows).await;
            if written == 0 {
                return Err(e);
            }
        }
        // The rows just written must be visible to the very next read; the
        // 5 s TTL would otherwise hide a fresh request from the dashboard.
        self.invalidate_cache();
        self.dirty.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Port of _write_requests_rowwise — one row per transaction so a bad
    /// row rolls back only itself. Never raises on a row-level failure; a
    /// genuinely unavailable database makes every row fail and the caller
    /// decides whether to propagate.
    async fn write_requests_rowwise(&self, sql: &str, rows: &[Vec<(&'static str, Val)>]) -> usize {
        let mut written = 0usize;
        for row in rows {
            let request_id = row
                .iter()
                .find(|(k, _)| *k == "request_id")
                .and_then(|(_, v)| match v {
                    Val::Text(Some(s)) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let ok: Result<(), sqlx::Error> = async {
                let mut tx = self.db.begin().await?;
                tx.execute(sql, row).await?;
                tx.commit().await
            }
            .await;
            match ok {
                Ok(()) => written += 1,
                Err(e) => {
                    // Terse on purpose: one malformed drain must not
                    // become megabytes of log.
                    tracing::warn!(request_id = %request_id, error = %e, "request_log_row_dropped");
                }
            }
        }
        written
    }

    // -- audit -------------------------------------------------------------------

    pub async fn write_audit(&self, evt: &LogEvent) -> Result<(), sqlx::Error> {
        let diff = serde_json::to_string(&evt.diff).expect("diff serializes");
        self.db
            .execute(
                "INSERT INTO audit_logs (ts, actor, action, target, diff) \
                 VALUES (:ts, :actor, :action, :target, :diff)",
                &[
                    ("ts", Val::real(evt.ts)),
                    ("actor", Val::text(evt.actor.as_str())),
                    ("action", Val::text(evt.action.as_str())),
                    ("target", Val::text(evt.target.as_str())),
                    ("diff", Val::text(diff)),
                ],
            )
            .await?;
        self.invalidate_cache();
        self.dirty.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Port of prune_old_audit (AUDIT #353: the audit trail was written on
    /// every admin mutation and never pruned). Nothing to roll up — the
    /// rows are simply deleted.
    pub async fn prune_old_audit(&self, retention_days: i64) -> Result<i64, sqlx::Error> {
        if retention_days <= 0 {
            return Ok(0);
        }
        let cutoff = now_epoch_s() - retention_days as f64 * 86400.0;
        let n = self
            .db
            .execute(
                "DELETE FROM audit_logs WHERE ts < :cutoff",
                &[("cutoff", Val::real(cutoff))],
            )
            .await?;
        self.invalidate_cache();
        Ok(n as i64)
    }

    /// Port of enforce_audit_cap — the count-based counterpart of the age
    /// prune, with the same id-tiebreak shape as enforce_log_cap.
    pub async fn enforce_audit_cap(&self, max_rows: i64) -> Result<i64, sqlx::Error> {
        if max_rows <= 0 {
            return Ok(0);
        }
        let row = self
            .db
            .fetch_optional("SELECT COUNT(*) FROM audit_logs", &[])
            .await?
            .expect("COUNT(*) always returns a row");
        let total = row.opt_int(0)?.unwrap_or(0);
        if total <= max_rows {
            return Ok(0);
        }
        let boundary = self
            .db
            .fetch_optional(
                "SELECT ts, id FROM audit_logs ORDER BY ts DESC, id DESC LIMIT 1 OFFSET :off",
                &[("off", Val::int(max_rows - 1))],
            )
            .await?;
        let Some(b) = boundary else { return Ok(0) };
        let cutoff_ts = b.opt_real(0)?.unwrap_or(0.0);
        let cutoff_id = b.opt_int(1)?.unwrap_or(0);
        let n = self
            .db
            .execute(
                "DELETE FROM audit_logs WHERE ts < :ts OR (ts = :ts AND id <= :id)",
                &[("ts", Val::real(cutoff_ts)), ("id", Val::int(cutoff_id))],
            )
            .await?;
        self.invalidate_cache();
        Ok(n as i64)
    }

    pub async fn audit_log_count(&self) -> Result<i64, sqlx::Error> {
        let row = self
            .db
            .fetch_optional("SELECT COUNT(*) FROM audit_logs", &[])
            .await?
            .expect("COUNT(*) always returns a row");
        Ok(row.opt_int(0)?.unwrap_or(0))
    }

    // -- reads --------------------------------------------------------------------

    /// Port of read_audit — newest-first rows shaped like
    /// public_dict(LogEvent) plus diff, deterministic under same-second
    /// mutations via the id DESC tiebreak.
    pub async fn read_audit(&self, limit: i64) -> Result<Vec<Map<String, Value>>, sqlx::Error> {
        let ckey = format!("read_audit|{limit}");
        if let Some(CacheVal::Rows(rows)) = self.cache_get(&ckey) {
            return Ok(rows);
        }
        let rows = self.read_audit_uncached(limit).await?;
        if !rows.is_empty() {
            self.cache_put(ckey, CacheVal::Rows(rows.clone()));
        }
        Ok(rows)
    }

    async fn read_audit_uncached(
        &self,
        limit: i64,
    ) -> Result<Vec<Map<String, Value>>, sqlx::Error> {
        let rows = self
            .db
            .fetch_all(
                "SELECT ts, actor, action, target, diff FROM audit_logs \
                 ORDER BY ts DESC, id DESC LIMIT :l",
                &[("l", Val::int(limit))],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let ts = r.opt_real(0)?.unwrap_or(0.0);
            let actor = r.opt_text(1)?.unwrap_or_default();
            let action = r.opt_text(2)?.unwrap_or_default();
            let target = r.opt_text(3)?.unwrap_or_default();
            let raw = r.opt_text(4)?;
            let diff: Value = match raw.as_deref() {
                Some(t) if !t.is_empty() => {
                    serde_json::from_str(t).unwrap_or(Value::Object(Map::new()))
                }
                _ => Value::Object(Map::new()),
            };
            // Same key set as public_dict(LogEvent) so the admin UI renders
            // DB-backed and ring-backed entries with one code path; the
            // Python writes the stored columns first, then the defaults.
            let mut d = Map::new();
            d.insert("ts".into(), num(ts));
            d.insert("actor".into(), Value::String(actor));
            d.insert("action".into(), Value::String(action));
            d.insert("target".into(), Value::String(target));
            d.insert("stream".into(), Value::String("audit".into()));
            d.insert("request_id".into(), Value::String(String::new()));
            d.insert("surface".into(), Value::String(String::new()));
            d.insert("key_alias".into(), Value::String(String::new()));
            d.insert("key_id".into(), Value::String(String::new()));
            d.insert("model_group".into(), Value::String(String::new()));
            d.insert("provider".into(), Value::String(String::new()));
            d.insert("provider_key_label".into(), Value::String(String::new()));
            d.insert("status".into(), Value::from(200));
            d.insert("error_code".into(), Value::String(String::new()));
            d.insert("error_message".into(), Value::String(String::new()));
            d.insert("tok_in".into(), Value::from(0));
            d.insert("tok_cached".into(), Value::from(0));
            d.insert("tok_cache_creation".into(), Value::from(0));
            d.insert("tok_reasoning".into(), Value::from(0));
            d.insert("tok_out".into(), Value::from(0));
            d.insert("usage_estimated".into(), Value::Bool(false));
            d.insert("tps".into(), num(0.0));
            d.insert("ttft_ms".into(), num(0.0));
            d.insert("latency_ms".into(), num(0.0));
            d.insert("cost".into(), num(0.0));
            d.insert("was_stream".into(), Value::Bool(false));
            d.insert("cache_hit".into(), Value::Bool(false));
            d.insert("cache_savings".into(), num(0.0));
            d.insert("response_cache_hit".into(), Value::Bool(false));
            d.insert("attempts".into(), Value::Array(Vec::new()));
            d.insert("translation_warnings".into(), Value::Array(Vec::new()));
            d.insert("request_body".into(), Value::Null);
            d.insert("response_body".into(), Value::Null);
            d.insert("level".into(), Value::String("info".into()));
            d.insert("message".into(), Value::String(String::new()));
            d.insert("diff".into(), diff);
            out.push(d);
        }
        Ok(out)
    }

    /// Port of read_requests — newest-first rows shaped like
    /// public_dict(LogEvent); minutes == 0 means all-time.
    ///
    /// key_ids scoping: None is unfiltered; non-empty restricts to those
    /// keys; an EMPTY list means the caller owns no keys and gets [] with
    /// no DB query (an empty list is NOT 'no filter' — treating it as
    /// unfiltered leaks every other user's rows).
    pub async fn read_requests(
        &self,
        limit: i64,
        key_ids: Option<&[String]>,
        minutes: i64,
        offset: i64,
    ) -> Result<Vec<Map<String, Value>>, sqlx::Error> {
        if key_ids.is_some_and(|k| k.is_empty()) {
            return Ok(Vec::new());
        }
        // The window and offset are part of the cache identity.
        let ckey = format!(
            "read_requests|{limit}|{:?}|{minutes}|{offset}",
            key_ids.map(|k| k.to_vec())
        );
        if let Some(CacheVal::Rows(rows)) = self.cache_get(&ckey) {
            return Ok(rows);
        }
        let result = self
            .read_requests_uncached(limit, key_ids, minutes, offset)
            .await?;
        if !result.is_empty() {
            self.cache_put(ckey, CacheVal::Rows(result.clone()));
        }
        Ok(result)
    }

    async fn read_requests_uncached(
        &self,
        limit: i64,
        key_ids: Option<&[String]>,
        minutes: i64,
        offset: i64,
    ) -> Result<Vec<Map<String, Value>>, sqlx::Error> {
        if key_ids.is_some_and(|k| k.is_empty()) {
            return Ok(Vec::new());
        }
        let cols = COLS.join(", ");
        let mut params: Vec<(&str, Val)> = vec![("l", Val::int(limit)), ("o", Val::int(offset))];
        let mut clauses: Vec<String> = Vec::new();
        if minutes > 0 {
            params.push(("cutoff", Val::real(now_epoch_s() - minutes as f64 * 60.0)));
            clauses.push("ts >= :cutoff".into());
        }
        if let Some(kids) = key_ids {
            if !kids.is_empty() {
                params.push(("kids", Val::Texts(kids.to_vec())));
                clauses.push("key_id IN :kids".into());
            }
        }
        let mut sql = "SELECT ".to_string() + &cols + " FROM request_logs";
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(" ORDER BY ts DESC, id DESC LIMIT :l OFFSET :o");
        let rows = self.db.fetch_all(&sql, &params).await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(request_row(&r)?);
        }
        Ok(out)
    }

    /// Port of read_request_by_id — the newest exact row, owner-scoped.
    pub async fn read_request_by_id(
        &self,
        request_id: &str,
        key_ids: Option<&[String]>,
    ) -> Result<Option<Map<String, Value>>, sqlx::Error> {
        if key_ids.is_some_and(|k| k.is_empty()) {
            return Ok(None);
        }
        let cols = COLS.join(", ");
        let mut sql =
            "SELECT ".to_string() + &cols + " FROM request_logs WHERE request_id = :request_id";
        let mut params: Vec<(&str, Val)> = vec![("request_id", Val::text(request_id))];
        if let Some(kids) = key_ids {
            if !kids.is_empty() {
                params.push(("kids", Val::Texts(kids.to_vec())));
                sql.push_str(" AND key_id IN :kids");
            }
        }
        sql.push_str(" ORDER BY ts DESC, id DESC LIMIT 1");
        let row = self.db.fetch_optional(&sql, &params).await?;
        let Some(r) = row else { return Ok(None) };
        let mut result = request_row(&r)?;
        // The one place usage_estimated is bool-ified (see the Python).
        let was = result["usage_estimated"].clone();
        result.insert("usage_estimated".into(), Value::Bool(was != 0));
        Ok(Some(result))
    }

    // -- overview -------------------------------------------------------------------

    /// Port of read_overview — DB-backed overview with the same shape as
    /// the in-memory stats.overview().
    pub async fn read_overview(
        &self,
        minutes: i64,
        key_ids: Option<&[String]>,
    ) -> Result<Map<String, Value>, sqlx::Error> {
        if key_ids.is_some_and(|k| k.is_empty()) {
            // Zero-row overview: the same shape the aggregate returns when
            // no rows match, so the frontend's empty state works unchanged.
            return Ok(zero_overview(minutes));
        }
        let ckey = format!("read_overview|{minutes}|{:?}", key_ids.map(|k| k.to_vec()));
        if let Some(CacheVal::One(v)) = self.cache_get(&ckey) {
            return Ok(v);
        }
        let result = self.read_overview_uncached(minutes, key_ids).await?;
        if result["requests"].as_i64().unwrap_or(0) > 0 {
            self.cache_put(ckey, CacheVal::One(result.clone()));
        }
        Ok(result)
    }

    async fn read_overview_uncached(
        &self,
        minutes: i64,
        key_ids: Option<&[String]>,
    ) -> Result<Map<String, Value>, sqlx::Error> {
        let now = now_epoch_s();
        let mut params: Vec<(&str, Val)> = Vec::new();
        if minutes > 0 {
            params.push(("cutoff", Val::real(now - minutes as f64 * 60.0)));
        }
        let kids: Option<Vec<String>> = key_ids.filter(|k| !k.is_empty()).map(|k| k.to_vec());
        if let Some(k) = &kids {
            params.push(("kids", Val::Texts(k.clone())));
        }
        let key_and = if kids.is_some() {
            " AND key_id IN :kids"
        } else {
            ""
        };
        let where_clause = if minutes > 0 {
            if kids.is_some() {
                "WHERE ts >= :cutoff AND key_id IN :kids"
            } else {
                "WHERE ts >= :cutoff"
            }
        } else if kids.is_some() {
            "WHERE key_id IN :kids"
        } else {
            ""
        };
        let row = self
            .db
            .fetch_optional(
                &("SELECT COUNT(*) AS requests, \
                   SUM(CASE WHEN status >= 400 OR error_code != '' THEN 1 ELSE 0 END) AS errors, \
                   COALESCE(SUM(tok_in), 0) AS tok_in, \
                   COALESCE(SUM(tok_cached), 0) AS tok_cached, \
                   COALESCE(SUM(tok_cache_creation), 0) AS tok_cache_creation, \
                   COALESCE(SUM(tok_reasoning), 0) AS tok_reasoning, \
                   COALESCE(SUM(tok_out), 0) AS tok_out, \
                   SUM(CASE WHEN usage_estimated = 1 THEN 1 ELSE 0 END) AS estimated_requests, \
                   SUM(CASE WHEN cache_hit = 1 OR tok_cached > 0 THEN 1 ELSE 0 END) AS cache_hits, \
                   SUM(CASE WHEN tps > 0 THEN 1 ELSE 0 END) AS tps_samples, \
                   SUM(CASE WHEN ttft_ms > 0 THEN 1 ELSE 0 END) AS ttft_samples, \
                   COALESCE(SUM(cost), 0) AS cost, \
                   COALESCE(SUM(cache_savings), 0) AS cache_savings \
                   FROM request_logs "
                    .to_string()
                    + where_clause),
                &params,
            )
            .await?
            .expect("aggregate SELECT always returns one row");
        let requests = row.opt_int(0)?.unwrap_or(0);
        let errors = row.opt_int(1)?.unwrap_or(0);
        let tok_in = row.opt_int(2)?.unwrap_or(0);
        let tok_cached = row.opt_int(3)?.unwrap_or(0);
        let tok_cc = row.opt_int(4)?.unwrap_or(0);
        let tok_reasoning = row.opt_int(5)?.unwrap_or(0);
        let tok_out = row.opt_int(6)?.unwrap_or(0);
        let estimated_requests = row.opt_int(7)?.unwrap_or(0);
        let cache_hits = row.opt_int(8)?.unwrap_or(0);
        let tps_samples_raw = row.opt_int(9)?.unwrap_or(0);
        let ttft_samples_raw = row.opt_int(10)?.unwrap_or(0);
        let cost = row.opt_real(11)?.unwrap_or(0.0);
        let cache_savings = row.opt_real(12)?.unwrap_or(0.0);

        // Rolled-up rows must still count, or the dashboard silently
        // shrinks every time the cap pruned.
        let roll = self.rollup_overview(minutes, key_ids).await?;
        let requests_total = requests + roll.requests;
        let errors_total = errors + roll.errors;
        let cache_hits_total = cache_hits + roll.cache_hits;

        // p95 from a bounded sample (max 5000 rows) to avoid a full scan.
        // Each subquery always starts 'WHERE <col> > 0', so the key filter
        // is appended as another AND term.
        let mut tps_values: Vec<f64> = Vec::new();
        let mut ttft_values: Vec<f64> = Vec::new();
        let mut lat_values: Vec<f64> = Vec::new();
        for (col, sink) in [
            ("tps", &mut tps_values),
            ("ttft_ms", &mut ttft_values),
            ("latency_ms", &mut lat_values),
        ] {
            let mut where_s = format!("WHERE {col} > 0");
            if minutes > 0 {
                where_s.push_str(" AND ts >= :cutoff");
            }
            where_s.push_str(key_and);
            let rows = self
                .db
                .fetch_all(
                    &("SELECT ".to_string()
                        + col
                        + " FROM request_logs "
                        + &where_s
                        + " ORDER BY id DESC LIMIT 5000"),
                    &params,
                )
                .await?;
            for r in rows {
                if let Some(v) = r.opt_num(0)? {
                    sink.push(v);
                }
            }
        }

        // Percentile over raw samples unioned with the rolled-up histogram;
        // fall back to the legacy scalar when a window's buckets predate
        // the histogram column.
        let pct = |samples: &[f64], series: &str| -> f64 {
            if let Some(h) = roll.hist.get(series) {
                return merge_percentile(samples, Some(h));
            }
            if !samples.is_empty() {
                return merge_percentile(samples, None);
            }
            roll.legacy_p95.get(series).copied().unwrap_or(0.0)
        };
        let tps_sum: f64 = tps_values.iter().sum::<f64>() + roll.tps_sum;
        let tps_n = tps_values.len() as i64 + roll.tps_count;

        let mut m = Map::new();
        m.insert("window_minutes".into(), Value::from(minutes));
        m.insert("generated_at".into(), num(now));
        m.insert("requests".into(), Value::from(requests_total));
        m.insert("errors".into(), Value::from(errors_total));
        m.insert(
            "error_rate".into(),
            num(if requests_total > 0 {
                round_to(errors_total as f64 / requests_total as f64, 4)
            } else {
                0.0
            }),
        );
        m.insert(
            "requests_per_minute".into(),
            num(if minutes > 0 {
                round_to(requests_total as f64 / (minutes as f64).max(1e-9), 2)
            } else {
                0.0
            }),
        );
        m.insert("tok_in".into(), Value::from(tok_in + roll.tok_in));
        m.insert(
            "tok_cached".into(),
            Value::from(tok_cached + roll.tok_cached),
        );
        m.insert(
            "tok_cache_creation".into(),
            Value::from(tok_cc + roll.tok_cache_creation),
        );
        m.insert(
            "tok_reasoning".into(),
            Value::from(tok_reasoning + roll.tok_reasoning),
        );
        m.insert("tok_out".into(), Value::from(tok_out + roll.tok_out));
        m.insert(
            "estimated_requests".into(),
            Value::from(estimated_requests + roll.estimated_requests),
        );
        m.insert("cache_hits".into(), Value::from(cache_hits_total));
        m.insert(
            "cache_hit_rate".into(),
            num(if requests_total > 0 {
                round_to(cache_hits_total as f64 / requests_total as f64, 4)
            } else {
                0.0
            }),
        );
        m.insert(
            "tps_avg".into(),
            num(if tps_n > 0 {
                round_to(tps_sum / tps_n as f64, 2)
            } else {
                0.0
            }),
        );
        m.insert("tps_p95".into(), num(round_to(pct(&tps_values, "tps"), 2)));
        // Coverage of tps_avg: only streaming requests with a measurable
        // generation window carry a sample; the numerator is the exact
        // per-window count, not the size of the capped sample.
        m.insert(
            "tps_sample_ratio".into(),
            num(sample_ratio(
                tps_samples_raw + roll.tps_count,
                requests_total,
            )),
        );
        m.insert(
            "ttft_p95_ms".into(),
            num(round_to(pct(&ttft_values, "ttft_ms"), 1)),
        );
        let ttft_samples_roll: i64 = roll
            .hist
            .get("ttft_ms")
            .map(|h| h.values().sum())
            .unwrap_or(0);
        m.insert(
            "ttft_sample_ratio".into(),
            num(sample_ratio(
                ttft_samples_raw + ttft_samples_roll,
                requests_total,
            )),
        );
        m.insert(
            "latency_p95_ms".into(),
            num(round_to(pct(&lat_values, "latency_ms"), 1)),
        );
        m.insert("cost".into(), num(round_to(cost + roll.cost, 6)));
        m.insert(
            "cache_savings".into(),
            num(round_to(cache_savings + roll.cache_savings, 6)),
        );
        Ok(m)
    }

    /// Port of _rollup_overview — additive totals over request_rollups for
    /// the same window, plus the merged per-series histogram and the legacy
    /// p95 fallbacks.
    async fn rollup_overview(
        &self,
        minutes: i64,
        key_ids: Option<&[String]>,
    ) -> Result<RollAgg, sqlx::Error> {
        let mut params: Vec<(&str, Val)> = Vec::new();
        let mut where_s = String::new();
        if minutes > 0 {
            params.push(("cutoff", Val::real(now_epoch_s() - minutes as f64 * 60.0)));
            where_s.push_str("WHERE bucket_ts >= :cutoff");
        }
        if let Some(kids) = key_ids.filter(|k| !k.is_empty()) {
            params.push(("kids", Val::Texts(kids.to_vec())));
            if where_s.is_empty() {
                where_s.push_str("WHERE key_id IN :kids");
            } else {
                where_s.push_str(" AND key_id IN :kids");
            }
        }
        let row = self
            .db
            .fetch_optional(
                &("SELECT COALESCE(SUM(requests), 0), \
                   COALESCE(SUM(errors), 0), \
                   COALESCE(SUM(estimated_requests), 0), \
                   COALESCE(SUM(cache_hits), 0), \
                   COALESCE(SUM(tok_in), 0), \
                   COALESCE(SUM(tok_cached), 0), \
                   COALESCE(SUM(tok_cache_creation), 0), \
                   COALESCE(SUM(tok_reasoning), 0), \
                   COALESCE(SUM(tok_out), 0), \
                   COALESCE(SUM(cost), 0), \
                   COALESCE(SUM(cache_savings), 0), \
                   COALESCE(SUM(tps_sum), 0), \
                   COALESCE(SUM(tps_count), 0), \
                   COALESCE(MAX(tps_p95), 0), \
                   COALESCE(MAX(ttft_p95_ms), 0), \
                   COALESCE(MAX(latency_p95_ms), 0) \
                   FROM request_rollups "
                    .to_string()
                    + &where_s),
                &params,
            )
            .await?
            .expect("aggregate SELECT always returns one row");
        let agg = RollAgg {
            requests: row.opt_int(0)?.unwrap_or(0),
            errors: row.opt_int(1)?.unwrap_or(0),
            estimated_requests: row.opt_int(2)?.unwrap_or(0),
            cache_hits: row.opt_int(3)?.unwrap_or(0),
            tok_in: row.opt_int(4)?.unwrap_or(0),
            tok_cached: row.opt_int(5)?.unwrap_or(0),
            tok_cache_creation: row.opt_int(6)?.unwrap_or(0),
            tok_reasoning: row.opt_int(7)?.unwrap_or(0),
            tok_out: row.opt_int(8)?.unwrap_or(0),
            cost: row.opt_real(9)?.unwrap_or(0.0),
            cache_savings: row.opt_real(10)?.unwrap_or(0.0),
            tps_sum: row.opt_real(11)?.unwrap_or(0.0),
            tps_count: row.opt_int(12)?.unwrap_or(0),
            legacy_p95: [
                ("tps".to_string(), row.opt_real(13)?.unwrap_or(0.0)),
                ("ttft_ms".to_string(), row.opt_real(14)?.unwrap_or(0.0)),
                ("latency_ms".to_string(), row.opt_real(15)?.unwrap_or(0.0)),
            ]
            .into_iter()
            .collect(),
            hist: HashMap::new(),
        };
        // Merge every bucket's histogram by series (in Rust, over the few
        // rows in the window — SQLite has no aggregate for JSON).
        // Python builds `SELECT p95_hist FROM request_rollups {where} AND
        // p95_hist != ''` when a window clause exists — the prefix belongs
        // in both branches or the statement starts at WHERE.
        let hsql = if where_s.is_empty() {
            "SELECT p95_hist FROM request_rollups WHERE p95_hist != ''".to_string()
        } else {
            "SELECT p95_hist FROM request_rollups ".to_string() + &where_s + " AND p95_hist != ''"
        };
        let mut hist: HashMap<String, Hist> = HashMap::new();
        let hrows = self.db.fetch_all(&hsql, &params).await?;
        for r in hrows {
            for (name, h) in decode_hists(r.opt_text(0)?.as_deref()) {
                let cur = hist.remove(&name).unwrap_or_default();
                hist.insert(name, hist::merge(&[cur, h]));
            }
        }
        Ok(RollAgg { hist, ..agg })
    }

    // -- timeseries --------------------------------------------------------------------

    /// Port of read_key_usage — hourly per-key spend and request series over
    /// the last `hours` (1..=720), raw rows plus rollups so history survives
    /// pruning. Every series is exactly `hours` long, oldest first.
    /// `Some(&[])` (non-admin with no keys) yields an empty `keys` map.
    pub async fn read_key_usage(
        &self,
        hours: i64,
        key_ids: Option<&[String]>,
    ) -> Result<Map<String, Value>, SinkError> {
        let bs: i64 = 3600;
        let hours = hours.clamp(1, 720);
        let now = now_epoch_s();
        let start = ((now / bs as f64).floor() as i64 - (hours - 1)) * bs;
        let mut keys: std::collections::BTreeMap<String, (Vec<f64>, Vec<i64>)> =
            std::collections::BTreeMap::new();
        if !key_ids.is_some_and(|k| k.is_empty()) {
            let mut params: Vec<(&str, Val)> =
                vec![("bs", Val::int(bs)), ("cutoff", Val::real(start as f64))];
            let mut kf = "";
            if let Some(k) = key_ids {
                params.push(("kids", Val::Texts(k.to_vec())));
                kf = " AND key_id IN :kids";
            }
            let (rb, bb) = if self.is_pg {
                ("FLOOR(ts / :bs) * :bs", "FLOOR(bucket_ts / :bs) * :bs")
            } else {
                (
                    "CAST(ts / :bs AS INTEGER) * :bs",
                    "CAST(bucket_ts / :bs AS INTEGER) * :bs",
                )
            };
            let sqls = [
                format!(
                    "SELECT key_id, {rb} AS b, SUM(cost), COUNT(*) FROM request_logs \
                     WHERE ts >= :cutoff AND key_id != ''{kf} GROUP BY key_id, b"
                ),
                format!(
                    "SELECT key_id, {bb} AS b, SUM(cost), SUM(requests) FROM request_rollups \
                     WHERE bucket_ts >= :cutoff AND key_id != ''{kf} GROUP BY key_id, b"
                ),
            ];
            for sql in &sqls {
                for r in self.db.fetch_all(sql, &params).await? {
                    let kid = r.text(0)?;
                    let b = r.opt_real(1)?.unwrap_or(0.0).floor() as i64;
                    let i = (b - start).div_euclid(bs);
                    if i < 0 || i >= hours {
                        continue;
                    }
                    let e = keys
                        .entry(kid)
                        .or_insert_with(|| (vec![0.0; hours as usize], vec![0; hours as usize]));
                    e.0[i as usize] += r.opt_real(2)?.unwrap_or(0.0);
                    e.1[i as usize] += r.opt_int(3)?.unwrap_or(0);
                }
            }
        }
        let mut km = Map::new();
        for (kid, (cost, reqs)) in keys {
            let mut s = Map::new();
            s.insert("cost".into(), Value::from(cost));
            s.insert("requests".into(), Value::from(reqs));
            km.insert(kid, Value::Object(s));
        }
        let mut out = Map::new();
        out.insert("bucket_seconds".into(), Value::from(bs));
        out.insert("start".into(), Value::from(start));
        out.insert("buckets".into(), Value::from(hours));
        out.insert("keys".into(), Value::Object(km));
        Ok(out)
    }

    /// Port of read_timeseries — DB-backed buckets with the same shape as
    /// the in-memory stats.timeseries(). minutes == 0 means all-time.
    pub async fn read_timeseries(
        &self,
        bucket_seconds: i64,
        metric: &str,
        minutes: i64,
        key_ids: Option<&[String]>,
    ) -> Result<Map<String, Value>, SinkError> {
        if !VALID_METRICS.contains(&metric) {
            return Err(SinkError::UnsupportedMetric(metric.to_string()));
        }
        if key_ids.is_some_and(|k| k.is_empty()) {
            // Zero-row timeseries must keep the fixed-grid bucket shape
            // (AUDIT #86), not collapse to [].
            return Ok(Self::read_timeseries_empty(bucket_seconds, metric, minutes));
        }
        let ckey = format!(
            "read_timeseries|{bucket_seconds}|{metric}|{minutes}|{:?}",
            key_ids.map(|k| k.to_vec())
        );
        if let Some(CacheVal::One(v)) = self.cache_get(&ckey) {
            return Ok(v);
        }
        let result = self
            .read_timeseries_uncached(bucket_seconds, metric, minutes, key_ids)
            .await?;
        if result["buckets"].as_array().is_some_and(|b| !b.is_empty()) {
            self.cache_put(ckey, CacheVal::One(result.clone()));
        }
        Ok(result)
    }

    /// Port of _read_timeseries_empty — zero-row timeseries with the same
    /// bucket grid as the DB path.
    pub fn read_timeseries_empty(
        bucket_seconds: i64,
        metric: &str,
        minutes: i64,
    ) -> Map<String, Value> {
        let n_fill: i64 = if minutes > 0 {
            (minutes * 60 / bucket_seconds).max(1)
        } else {
            0
        };
        let mut bucket_start =
            (now_epoch_s() / bucket_seconds as f64).floor() as i64 * bucket_seconds;
        if minutes > 0 {
            bucket_start -= (n_fill - 1) * bucket_seconds;
        }
        let mut buckets: Vec<Value> = Vec::new();
        for i in 0..n_fill {
            let t = bucket_start + i * bucket_seconds;
            let mut b = Map::new();
            b.insert("t".into(), Value::from(t));
            if metric == "tokens" {
                b.insert("tok_in".into(), Value::from(0));
                b.insert("tok_cached".into(), Value::from(0));
                b.insert("tok_cache_creation".into(), Value::from(0));
                b.insert("tok_reasoning".into(), Value::from(0));
                b.insert("tok_out".into(), Value::from(0));
            } else {
                b.insert("tps_avg".into(), num(0.0));
                b.insert("tps_p95".into(), num(0.0));
                b.insert("tps_sample_ratio".into(), num(0.0));
            }
            buckets.push(Value::Object(b));
        }
        let mut m = Map::new();
        m.insert("bucket_seconds".into(), Value::from(bucket_seconds));
        m.insert("metric".into(), Value::String(metric.to_string()));
        m.insert("buckets".into(), Value::Array(buckets));
        m
    }

    async fn read_timeseries_uncached(
        &self,
        bucket_seconds: i64,
        metric: &str,
        minutes: i64,
        key_ids: Option<&[String]>,
    ) -> Result<Map<String, Value>, sqlx::Error> {
        use std::collections::hash_map::Entry;
        let now = now_epoch_s();
        let mut params: Vec<(&str, Val)> = vec![("bs", Val::int(bucket_seconds))];
        let kids: Option<Vec<String>> = key_ids.filter(|k| !k.is_empty()).map(|k| k.to_vec());
        let mut where_ts = String::new();
        if minutes > 0 {
            params.push(("cutoff", Val::real(now - minutes as f64 * 60.0)));
            where_ts.push_str("WHERE ts >= :cutoff");
        }
        if let Some(k) = &kids {
            params.push(("kids", Val::Texts(k.clone())));
            if where_ts.is_empty() {
                where_ts.push_str("WHERE key_id IN :kids");
            } else {
                where_ts.push_str(" AND key_id IN :kids");
            }
        }
        let mut bucket_start = (now / bucket_seconds as f64).floor() as i64 * bucket_seconds;
        let mut n_buckets: i64 = 0;
        if minutes > 0 {
            n_buckets = (minutes * 60 / bucket_seconds).max(1);
            bucket_start -= (n_buckets - 1) * bucket_seconds;
        }

        // Raw buckets. Postgres has FLOOR (double precision); sqlx's bundled
        // SQLite is not compiled with the math functions, but epoch ts is
        // never negative, so truncation via CAST is the same value there.
        let raw_bucket = if self.is_pg {
            "FLOOR(ts / :bs) * :bs"
        } else {
            "CAST(ts / :bs AS INTEGER) * :bs"
        };
        let sql_raw = format!(
            "SELECT {raw_bucket} AS bucket_t, \
                   SUM(tok_in), SUM(tok_cached), SUM(tok_cache_creation), \
                   SUM(tok_reasoning), SUM(tok_out), \
                   SUM(CASE WHEN tps > 0 THEN tps ELSE 0 END) AS tps_sum, \
                   COUNT(CASE WHEN tps > 0 THEN 1 END) AS tps_count, \
                   MAX(CASE WHEN tps > 0 THEN tps ELSE 0 END) AS tps_max, \
                   COUNT(*) AS req_count \
                   FROM request_logs {where_ts} GROUP BY bucket_t ORDER BY bucket_t"
        );
        let rows = self.db.fetch_all(&sql_raw, &params).await?;
        let mut by_t: HashMap<i64, Option<BucketAgg>> = HashMap::new();
        for r in rows {
            let t = r.opt_real(0)?.unwrap_or(0.0).floor() as i64;
            by_t.insert(t, Some(BucketAgg::from_row(&r)?));
        }

        // Rolled-up buckets cover rows the cap already deleted; re-bucketed
        // onto the same grid. An hour lands in the bucket its start falls
        // in, so the series total stays exact while the sub-hour placement
        // is approximate.
        let mut roll_where = String::new();
        if minutes > 0 {
            roll_where.push_str("WHERE bucket_ts >= :cutoff");
        }
        if let Some(_k) = &kids {
            if roll_where.is_empty() {
                roll_where.push_str("WHERE key_id IN :kids");
            } else {
                roll_where.push_str(" AND key_id IN :kids");
            }
        }
        let roll_bucket = if self.is_pg {
            "FLOOR(bucket_ts / :bs) * :bs"
        } else {
            "CAST(bucket_ts / :bs AS INTEGER) * :bs"
        };
        let roll_rows = self
            .db
            .fetch_all(
                &format!(
                    "SELECT {roll_bucket} AS bucket_t, \
                   SUM(tok_in), SUM(tok_cached), SUM(tok_cache_creation), \
                   SUM(tok_reasoning), SUM(tok_out), \
                   SUM(tps_sum) AS tps_sum, SUM(tps_count) AS tps_count, \
                   MAX(tps_p95) AS tps_max, SUM(requests) AS req_count \
                   FROM request_rollups {roll_where} GROUP BY bucket_t ORDER BY bucket_t"
                ),
                &params,
            )
            .await?;
        for r in roll_rows {
            let t = r.opt_real(0)?.unwrap_or(0.0).floor() as i64;
            let roll_bucket = BucketAgg::from_row(&r)?;
            match by_t.entry(t) {
                Entry::Occupied(mut o) => match o.get_mut() {
                    Some(raw) => *raw = BucketAgg::merge(raw, &roll_bucket),
                    slot => *slot = Some(roll_bucket),
                },
                Entry::Vacant(v) => {
                    v.insert(Some(roll_bucket));
                }
            }
        }

        // Zero-fill to a dense array so the chart has no gaps; bounded
        // windows always fill exactly n_buckets (the shape contract).
        let first_t: i64;
        if minutes > 0 {
            first_t = bucket_start;
        } else if !by_t.is_empty() {
            first_t = *by_t.keys().min().expect("non-empty here");
            n_buckets = (by_t.keys().max().expect("non-empty here") - first_t) / bucket_seconds + 1;
        } else {
            n_buckets = 0;
            // first_t is never read below: n_buckets == 0 guards the
            // whole block, but every branch must still initialize it.
            first_t = 0;
        }
        if n_buckets > 0 {
            // A populated bucket can sit OUTSIDE the grid (a cutoff falling
            // mid-bucket): fold it into the edge slot rather than emitting
            // an n+1-entry answer (AUDIT #397) or dropping real traffic.
            let last_t = first_t + (n_buckets - 1) * bucket_seconds;
            let below: Vec<i64> = by_t.keys().copied().filter(|t| *t < first_t).collect();
            for t in below {
                if let Some(s) = by_t.remove(&t).flatten() {
                    match by_t.entry(first_t) {
                        Entry::Occupied(mut o) => match o.get_mut() {
                            Some(cur) => *cur = BucketAgg::merge(cur, &s),
                            slot => *slot = Some(s),
                        },
                        Entry::Vacant(v) => {
                            v.insert(Some(s));
                        }
                    }
                }
            }
            let above: Vec<i64> = by_t.keys().copied().filter(|t| *t > last_t).collect();
            for t in above {
                if let Some(s) = by_t.remove(&t).flatten() {
                    match by_t.entry(last_t) {
                        Entry::Occupied(mut o) => match o.get_mut() {
                            Some(cur) => *cur = BucketAgg::merge(cur, &s),
                            slot => *slot = Some(s),
                        },
                        Entry::Vacant(v) => {
                            v.insert(Some(s));
                        }
                    }
                }
            }
        }
        for i in 0..n_buckets {
            let t = first_t + i * bucket_seconds;
            by_t.entry(t).or_insert(None);
        }

        let mut buckets: Vec<Value> = Vec::with_capacity(by_t.len());
        for (t, r) in by_t {
            let mut b = Map::new();
            b.insert("t".into(), Value::from(t));
            if metric == "tokens" {
                b.insert(
                    "tok_in".into(),
                    Value::from(r.as_ref().map_or(0, |x| x.tok_in)),
                );
                b.insert(
                    "tok_cached".into(),
                    Value::from(r.as_ref().map_or(0, |x| x.tok_cached)),
                );
                b.insert(
                    "tok_cache_creation".into(),
                    Value::from(r.as_ref().map_or(0, |x| x.tok_cache_creation)),
                );
                b.insert(
                    "tok_reasoning".into(),
                    Value::from(r.as_ref().map_or(0, |x| x.tok_reasoning)),
                );
                b.insert(
                    "tok_out".into(),
                    Value::from(r.as_ref().map_or(0, |x| x.tok_out)),
                );
            } else {
                b.insert(
                    "tps_avg".into(),
                    num(match &r {
                        Some(a) if a.tps_count > 0 => round_to(a.tps_sum / a.tps_count as f64, 2),
                        _ => 0.0,
                    }),
                );
                b.insert(
                    "tps_p95".into(),
                    num(match &r {
                        Some(a) => round_to(a.tps_max, 2),
                        None => 0.0,
                    }),
                );
                b.insert(
                    "tps_sample_ratio".into(),
                    num(if let Some(a) = &r {
                        sample_ratio(a.tps_count, a.req_count)
                    } else {
                        0.0
                    }),
                );
            }
            buckets.push(Value::Object(b));
        }
        buckets.sort_by_key(|b| b["t"].as_i64().unwrap_or(0));

        let mut m = Map::new();
        m.insert("bucket_seconds".into(), Value::from(bucket_seconds));
        m.insert("metric".into(), Value::String(metric.to_string()));
        m.insert("buckets".into(), Value::Array(buckets));
        Ok(m)
    }

    // -- retroactive pricing ---------------------------------------------------------

    /// Port of reprice_unpriced_history — retroactive pricing true-up for
    /// rows logged before their model was priced (the cost engine prices
    /// unpriced models at 0; this recomputes them and returns the per-key
    /// spend delta so the caller can true up virtual-key budgets).
    ///
    /// rate_for(provider) returns the row's OWN provider's effective rate —
    /// the Python passes a callable for exactly this reason, so two rows on
    /// the same model served by two accounts get two prices.
    /// includes_cached(provider_type, model_id) carries the
    /// gateway.prompt_includes_cached rule (the Python inlines it with a
    /// lazy route_for_model import for the opencode adapter — kept as a
    /// closure here so this module stays free of cost/router/provider
    /// imports, mirroring the Python's design note).
    pub async fn reprice_unpriced_history(
        &self,
        match_tail: &str,
        rate_for: &(dyn Fn(&str) -> Option<RateEntry> + Sync),
        includes_cached: &(dyn Fn(&str, &str) -> bool + Sync),
    ) -> Result<HashMap<String, f64>, sqlx::Error> {
        let mut key_deltas: HashMap<String, f64> = HashMap::new();
        let batch: i64 = 500;
        let mut last_id: i64 = -1; // keyset pagination — immune to offset drift
        loop {
            let rows = self
                .db
                .fetch_all(
                    "SELECT id, key_id, tok_in, tok_cached, tok_cache_creation, tok_out, cost, \
                     attempts FROM request_logs WHERE cost = 0 AND id > :last ORDER BY id LIMIT :b",
                    &[("last", Val::int(last_id)), ("b", Val::int(batch))],
                )
                .await?;
            if rows.is_empty() {
                break;
            }
            last_id = rows[rows.len() - 1].opt_int(0)?.unwrap_or(0);
            let mut updates: Vec<(i64, f64)> = Vec::new();
            for r in rows {
                let rid = r.opt_int(0)?.unwrap_or(0);
                let key_id = r.opt_text(1)?.unwrap_or_default();
                let tok_in = r.opt_int(2)?.unwrap_or(0);
                let tok_cached = r.opt_int(3)?.unwrap_or(0);
                let tok_cc = r.opt_int(4)?.unwrap_or(0);
                let tok_out = r.opt_int(5)?.unwrap_or(0);
                let cost = r.opt_real(6)?.unwrap_or(0.0);
                let attempts = r.opt_text(7)?;
                let Some(serving) = serving_attempt(attempts.as_deref(), Some(match_tail)) else {
                    continue;
                };
                let provider = serving
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let Some(entry) = rate_for(&provider) else {
                    continue;
                };
                let per_in = entry.input_cost_per_token;
                let per_out = entry.output_cost_per_token;
                let per_cached = entry.cache_read_input_cost_per_token.unwrap_or(per_in);
                let per_cc = entry.cache_creation_input_cost_per_token.unwrap_or(per_in);
                let model_id = serving
                    .get("model_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let inc = includes_cached(&provider, &model_id);
                // Mirror gateway.prompt_includes_cached: the flag follows
                // the wire shape of the usage, not the provider type (AUDIT
                // #227 is the bug this rule fixed).
                let uncached_prompt = if inc {
                    (tok_in - tok_cached).max(0)
                } else {
                    tok_in
                };
                let new_cost = round_to(
                    uncached_prompt as f64 * per_in
                        + tok_cached as f64 * per_cached
                        + tok_cc as f64 * per_cc
                        + tok_out as f64 * per_out,
                    8,
                );
                if new_cost <= 0.0 {
                    continue;
                }
                updates.push((rid, new_cost));
                if !key_id.is_empty() {
                    *key_deltas.entry(key_id).or_insert(0.0) += new_cost - cost;
                }
            }
            if !updates.is_empty() {
                let mut tx = self.db.begin().await?;
                for (rid, c) in &updates {
                    tx.execute(
                        "UPDATE request_logs SET cost = :c WHERE id = :id AND cost = 0",
                        &[("c", Val::real(*c)), ("id", Val::int(*rid))],
                    )
                    .await?;
                }
                tx.commit().await?;
                // Cached reads must not keep serving the pre-reprice cost.
                self.invalidate_cache();
            }
        }
        // Rolled-up rows carry the same unpriced traffic in aggregate form;
        // without this pass a price added later would only correct the rows
        // still in request_logs.
        let rollup_deltas = self.reprice_rolled_up(match_tail, rate_for).await?;
        for (k, delta) in rollup_deltas {
            *key_deltas.entry(k).or_insert(0.0) += delta;
        }
        Ok(key_deltas)
    }

    /// Port of _reprice_rolled_up — reprice request_rollups rows whose
    /// model now has a price. Idempotent: the unpriced token columns are
    /// zeroed as the cost is written, so a second call finds nothing to do.
    async fn reprice_rolled_up(
        &self,
        match_tail: &str,
        rate_for: &(dyn Fn(&str) -> Option<RateEntry> + Sync),
    ) -> Result<HashMap<String, f64>, sqlx::Error> {
        let mut key_deltas: HashMap<String, f64> = HashMap::new();
        // SQL narrows candidates on slash-tails (LIKE cannot express the
        // segment boundary, and the key may be the LONGER side); the
        // whole-segment rule decides below.
        let tails = slash_tails(match_tail);
        let like_suffixes: Vec<String> = tails
            .iter()
            .map(|t| {
                format!(
                    "%/{}",
                    t.replace('\\', "\\\\")
                        .replace('%', "\\%")
                        .replace('_', "\\_")
                )
            })
            .collect();
        let mut clauses = vec!["serving_model = :tail".to_string()];
        let mut owned: Vec<(String, Val)> = vec![("tail".to_string(), Val::text(match_tail))];
        for (i, v) in like_suffixes.iter().enumerate() {
            clauses.push(format!("serving_model LIKE :like{i} ESCAPE '\\'"));
            owned.push((format!("like{i}"), Val::text(v.clone())));
        }
        let mut sorted_tails = tails.clone();
        sorted_tails.sort();
        for (i, tv) in sorted_tails.iter().enumerate() {
            clauses.push(format!("serving_model = :tail{i}"));
            owned.push((format!("tail{i}"), Val::text(tv.clone())));
        }
        let params: Vec<(&str, Val)> = owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let rows = self
            .db
            .fetch_all(
                &("SELECT id, key_id, provider, serving_model, unpriced_requests, \
                   unpriced_tok_in, unpriced_tok_cached, unpriced_tok_cache_creation, \
                   unpriced_tok_out FROM request_rollups WHERE unpriced_requests > 0 AND ("
                    .to_string()
                    + &clauses.join(" OR ")
                    + ")"),
                &params,
            )
            .await?;
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|r| {
                shares_model_tail(
                    match_tail,
                    r.opt_text(3).ok().flatten().unwrap_or_default().as_str(),
                )
            })
            .collect();
        if rows.is_empty() {
            return Ok(key_deltas);
        }
        let mut updates: Vec<(i64, f64)> = Vec::new();
        for r in rows {
            let rid = r.opt_int(0)?.unwrap_or(0);
            let key_id = r.opt_text(1)?.unwrap_or_default();
            let provider = r.opt_text(2)?.unwrap_or_default();
            let ti = r.opt_int(5)?.unwrap_or(0);
            let tc = r.opt_int(6)?.unwrap_or(0);
            let tcc = r.opt_int(7)?.unwrap_or(0);
            let to = r.opt_int(8)?.unwrap_or(0);
            let Some(entry) = rate_for(&provider) else {
                continue;
            };
            let per_in = entry.input_cost_per_token;
            let per_out = entry.output_cost_per_token;
            let per_cached = entry.cache_read_input_cost_per_token.unwrap_or(per_in);
            let per_cc = entry.cache_creation_input_cost_per_token.unwrap_or(per_in);
            let uncached_prompt = (ti - tc).max(0);
            let new_cost = round_to(
                uncached_prompt as f64 * per_in
                    + tc as f64 * per_cached
                    + tcc as f64 * per_cc
                    + to as f64 * per_out,
                8,
            );
            if new_cost <= 0.0 {
                continue;
            }
            updates.push((rid, new_cost));
            if !key_id.is_empty() {
                *key_deltas.entry(key_id).or_insert(0.0) += new_cost;
            }
        }
        if !updates.is_empty() {
            let mut tx = self.db.begin().await?;
            for (rid, c) in &updates {
                // Add the cost and clear the unpriced counters in one
                // statement, so a concurrent reader never sees the cost
                // applied twice.
                tx.execute(
                    "UPDATE request_rollups SET cost = cost + :c, unpriced_requests = 0, \
                     unpriced_tok_in = 0, unpriced_tok_cached = 0, \
                     unpriced_tok_cache_creation = 0, unpriced_tok_out = 0 \
                     WHERE id = :id AND unpriced_requests > 0",
                    &[("c", Val::real(*c)), ("id", Val::int(*rid))],
                )
                .await?;
            }
            tx.commit().await?;
            self.invalidate_cache();
        }
        Ok(key_deltas)
    }
}

// ---------------------------------------------------------------------------
// statics
// ---------------------------------------------------------------------------

/// Port of DBSink._is_2xx — the gateway records AttemptRecord.status as a
/// STRING ('ok', 'http_429', ...) and only hand-built fixtures use the
/// integer form; bool is an int subclass in Python, so excluded explicitly.
pub fn is_2xx(status: Option<&Value>) -> bool {
    match status {
        Some(Value::Bool(_)) => false,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|i| (200..300).contains(&i)),
        Some(Value::String(s)) => s == "ok" || s == "ok_after_refresh",
        _ => false,
    }
}

/// Port of _model_id_from_attempt — the provider-native model id. Strips
/// the row's exact model_group prefix when it matches (a slash-bearing
/// group is the normal shape here: 'stealth/ox-alpha'); falls back to a
/// first-segment strip for failed-over rows whose serving group was never
/// recorded. Returns "" when nothing can be recovered.
pub fn model_id_from_attempt(serving: &Map<String, Value>, group: Option<&str>) -> String {
    if let Some(Value::String(recorded)) = serving.get("model_id") {
        if !recorded.is_empty() {
            return recorded.clone();
        }
    }
    let Value::String(dep) = serving.get("deployment").cloned().unwrap_or(Value::Null) else {
        return String::new();
    };
    if dep.is_empty() {
        return String::new();
    }
    if let Some(g) = group {
        if let Some(rest) = dep.strip_prefix(&format!("{g}/")) {
            return rest.to_string();
        }
    }
    match dep.split_once('/') {
        None => dep.clone(),
        Some((_, rest)) => rest.to_string(),
    }
}

/// Port of _serving_attempt — the LAST 2xx attempt (the deployment whose
/// response produced the row's usage and cost; last, not first, because a
/// 200 whose body fails to decode is recorded ok and then retried),
/// falling back to the last attempt for pure failures. match_tail = None
/// skips the model test (the rollup uses that to learn which model served
/// a row). The model match is on whole '/'-boundary path segments, never a
/// bare string suffix (round 65's mispricing collision).
pub fn serving_attempt(
    attempts_json: Option<&str>,
    match_tail: Option<&str>,
) -> Option<Map<String, Value>> {
    let t = attempts_json?;
    if t.is_empty() {
        return None;
    }
    let Value::Array(entries) = serde_json::from_str::<Value>(t).ok()? else {
        return None;
    };
    if entries.is_empty() {
        return None;
    }
    let dicts: Vec<Map<String, Value>> = entries
        .into_iter()
        .map(|a| a.as_object().cloned().unwrap_or_default())
        .collect();
    let serving = dicts
        .iter()
        .rev()
        .find(|a| is_2xx(a.get("status")))
        .cloned()
        .unwrap_or_else(|| dicts[dicts.len() - 1].clone());
    let Some(tail) = match_tail else {
        return Some(serving);
    };
    let recorded = serving
        .get("model_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(rec) = recorded {
        // Mirror CostEngine._lookup in BOTH directions (whole remaining
        // path segments), so 'vendor/ox-alpha' is not a tail of
        // 'stealth/ox-alpha' nor the reverse.
        return if shares_model_tail(tail, rec) {
            Some(serving)
        } else {
            None
        };
    }
    let dep = serving
        .get("deployment")
        .and_then(Value::as_str)
        .unwrap_or("");
    if dep.ends_with(&format!("/{tail}")) {
        Some(serving)
    } else {
        None
    }
}

async fn table_cols(
    tx: &mut LogTx,
    table: &str,
    is_pg: bool,
) -> Result<HashSet<String>, sqlx::Error> {
    if is_pg {
        let rows = tx
            .fetch_all(
                &format!(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_schema = current_schema() AND table_name = '{table}'"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.opt_text(0).ok().flatten())
            .collect::<HashSet<String>>())
    } else {
        let rows = tx
            .fetch_all(&format!("PRAGMA table_info({table})"), &[])
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.opt_text(1).ok().flatten())
            .collect::<HashSet<String>>())
    }
}

/// Port of _migrate — additive column/index changes, idempotent. The
/// rollup widening MUST run before the unique index is recreated (the
/// index covers serving_model, added after first release).
async fn migrate(tx: &mut LogTx, is_pg: bool) -> Result<(), sqlx::Error> {
    let cols = table_cols(tx, "request_logs", is_pg).await?;
    for (col, decl) in [
        ("request_body", "TEXT"),
        ("response_body", "TEXT"),
        ("key_id", "TEXT DEFAULT ''"),
        ("tok_cache_creation", "INTEGER DEFAULT 0"),
        ("response_cache_hit", "INTEGER DEFAULT 0"),
        ("translation_warnings", "TEXT DEFAULT '[]'"),
        ("usage_estimated", "INTEGER DEFAULT 0"),
        ("error_message", "TEXT DEFAULT ''"),
    ] {
        if !cols.contains(col) {
            tx.execute(
                &format!("ALTER TABLE request_logs ADD COLUMN {col} {decl}"),
                &[],
            )
            .await?;
        }
    }
    let rcols = table_cols(tx, "request_rollups", is_pg).await?;
    for (col, decl) in ROLLUP_MIGRATE_COLUMNS {
        // The loop yields &(&str, &str): `contains` borrows the str, so
        // deref the double reference once (HashSet<String> borrows as str).
        if !rcols.contains(*col) {
            tx.execute(
                &format!("ALTER TABLE request_rollups ADD COLUMN {col} {decl}"),
                &[],
            )
            .await?;
        }
    }
    // The rollup unique index gained serving_model as a dimension; drop +
    // recreate so a database created by the earlier 4-column version does
    // not keep the narrower index (every ON CONFLICT target would fail).
    tx.execute("DROP INDEX IF EXISTS idx_rollup_unique", &[])
        .await?;
    for idx in [
        "CREATE INDEX IF NOT EXISTS idx_request_logs_ts ON request_logs(ts)",
        "CREATE INDEX IF NOT EXISTS idx_request_logs_key_id ON request_logs(key_id)",
        "CREATE INDEX IF NOT EXISTS idx_request_logs_request_id ON request_logs(request_id)",
        "CREATE INDEX IF NOT EXISTS idx_audit_logs_ts ON audit_logs(ts)",
        "CREATE INDEX IF NOT EXISTS idx_rollup_bucket ON request_rollups(bucket_ts)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_rollup_unique ON request_rollups(bucket_ts, \
         key_id, model_group, provider, serving_model)",
    ] {
        tx.execute(idx, &[]).await?;
    }
    // Drop indexes an earlier version created for queries that were never
    // written (CREATE INDEX IF NOT EXISTS is additive, so an existing
    // database would keep them forever without this).
    for idx in [
        "DROP INDEX IF EXISTS idx_request_logs_key_alias",
        "DROP INDEX IF EXISTS idx_request_logs_model_group",
    ] {
        tx.execute(idx, &[]).await?;
    }
    Ok(())
}

/// Port of DBSink._row — one LogEvent as an INSERT bind list.
fn log_event_row(e: &LogEvent) -> Vec<(&'static str, Val)> {
    vec![
        ("ts", Val::real(e.ts)),
        ("request_id", Val::text(e.request_id.as_str())),
        ("surface", Val::text(e.surface.as_str())),
        ("key_alias", Val::text(e.key_alias.as_str())),
        ("key_id", Val::text(e.key_id.as_str())),
        ("model_group", Val::text(e.model_group.as_str())),
        ("provider", Val::text(e.provider.as_str())),
        (
            "provider_key_label",
            Val::text(e.provider_key_label.as_str()),
        ),
        ("status", Val::int(e.status)),
        ("error_code", Val::text(e.error_code.as_str())),
        ("error_message", Val::text(e.error_message.as_str())),
        ("tok_in", Val::int(e.tok_in)),
        ("tok_cached", Val::int(e.tok_cached)),
        ("tok_cache_creation", Val::int(e.tok_cache_creation)),
        ("tok_reasoning", Val::int(e.tok_reasoning)),
        ("tok_out", Val::int(e.tok_out)),
        ("usage_estimated", Val::int(i64::from(e.usage_estimated))),
        ("tps", Val::real(e.tps)),
        ("ttft_ms", Val::real(e.ttft_ms)),
        ("latency_ms", Val::real(e.latency_ms)),
        ("cost", Val::real(e.cost)),
        ("was_stream", Val::int(i64::from(e.was_stream))),
        ("cache_hit", Val::int(i64::from(e.cache_hit))),
        ("cache_savings", Val::real(e.cache_savings)),
        (
            "response_cache_hit",
            Val::int(i64::from(e.response_cache_hit)),
        ),
        (
            "attempts",
            Val::text(serde_json::to_string(&e.attempts).unwrap_or_else(|_| "[]".into())),
        ),
        (
            "translation_warnings",
            Val::text(
                serde_json::to_string(&e.translation_warnings).unwrap_or_else(|_| "[]".into()),
            ),
        ),
        (
            "request_body",
            match &e.request_body {
                Some(v) => Val::text(serde_json::to_string(v).expect("body serializes")),
                None => Val::Text(None),
            },
        ),
        (
            "response_body",
            match &e.response_body {
                Some(v) => Val::text(serde_json::to_string(v).expect("body serializes")),
                None => Val::Text(None),
            },
        ),
    ]
}

fn num(v: f64) -> Value {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// Port of _request_row — add the public-log fields to one stored row. Key
/// order matches the Python exactly: the 29 stored columns first, then the
/// seven appended fields (stream, level, message, actor, action, target,
/// diff) — note the ring path (public_dict) orders differently; both are
/// the Python's actual behavior and the port reproduces each verbatim.
fn request_row(r: &LogRow) -> Result<Map<String, Value>, sqlx::Error> {
    let parse_or = |t: Option<String>, fallback: Value| -> Value {
        match t.as_deref() {
            Some(s) if !s.is_empty() => serde_json::from_str(s).unwrap_or(fallback),
            _ => fallback,
        }
    };
    let mut d = Map::new();
    d.insert("ts".into(), num(r.opt_real(0)?.unwrap_or(0.0)));
    d.insert(
        "request_id".into(),
        Value::String(r.opt_text(1)?.unwrap_or_default()),
    );
    d.insert(
        "surface".into(),
        Value::String(r.opt_text(2)?.unwrap_or_default()),
    );
    d.insert(
        "key_alias".into(),
        Value::String(r.opt_text(3)?.unwrap_or_default()),
    );
    d.insert(
        "key_id".into(),
        Value::String(r.opt_text(4)?.unwrap_or_default()),
    );
    d.insert(
        "model_group".into(),
        Value::String(r.opt_text(5)?.unwrap_or_default()),
    );
    d.insert(
        "provider".into(),
        Value::String(r.opt_text(6)?.unwrap_or_default()),
    );
    d.insert(
        "provider_key_label".into(),
        Value::String(r.opt_text(7)?.unwrap_or_default()),
    );
    d.insert("status".into(), Value::from(r.opt_int(8)?.unwrap_or(200)));
    d.insert(
        "error_code".into(),
        Value::String(r.opt_text(9)?.unwrap_or_default()),
    );
    d.insert(
        "error_message".into(),
        Value::String(r.opt_text(10)?.unwrap_or_default()),
    );
    d.insert("tok_in".into(), Value::from(r.opt_int(11)?.unwrap_or(0)));
    d.insert(
        "tok_cached".into(),
        Value::from(r.opt_int(12)?.unwrap_or(0)),
    );
    d.insert(
        "tok_cache_creation".into(),
        Value::from(r.opt_int(13)?.unwrap_or(0)),
    );
    d.insert(
        "tok_reasoning".into(),
        Value::from(r.opt_int(14)?.unwrap_or(0)),
    );
    d.insert("tok_out".into(), Value::from(r.opt_int(15)?.unwrap_or(0)));
    // (Parity: _request_row leaves usage_estimated as the stored int —
    // only read_request_by_id bool-ifies it.)
    d.insert(
        "usage_estimated".into(),
        Value::from(r.opt_int(16)?.unwrap_or(0)),
    );
    d.insert("tps".into(), num(r.opt_real(17)?.unwrap_or(0.0)));
    d.insert("ttft_ms".into(), num(r.opt_real(18)?.unwrap_or(0.0)));
    d.insert("latency_ms".into(), num(r.opt_real(19)?.unwrap_or(0.0)));
    d.insert("cost".into(), num(r.opt_real(20)?.unwrap_or(0.0)));
    d.insert(
        "was_stream".into(),
        Value::Bool(r.opt_int(21)?.unwrap_or(0) != 0),
    );
    d.insert(
        "cache_hit".into(),
        Value::Bool(r.opt_int(22)?.unwrap_or(0) != 0),
    );
    d.insert("cache_savings".into(), num(r.opt_real(23)?.unwrap_or(0.0)));
    d.insert(
        "response_cache_hit".into(),
        Value::Bool(r.opt_int(24)?.unwrap_or(0) != 0),
    );
    d.insert(
        "attempts".into(),
        parse_or(r.opt_text(25)?, Value::Array(Vec::new())),
    );
    d.insert(
        "translation_warnings".into(),
        parse_or(r.opt_text(26)?, Value::Array(Vec::new())),
    );
    d.insert(
        "request_body".into(),
        parse_or(r.opt_text(27)?, Value::Null),
    );
    d.insert(
        "response_body".into(),
        parse_or(r.opt_text(28)?, Value::Null),
    );
    d.insert("stream".into(), Value::String("request".into()));
    d.insert("level".into(), Value::String(String::new()));
    d.insert("message".into(), Value::String(String::new()));
    d.insert("actor".into(), Value::String(String::new()));
    d.insert("action".into(), Value::String(String::new()));
    d.insert("target".into(), Value::String(String::new()));
    d.insert("diff".into(), Value::Object(Map::new()));
    Ok(d)
}

/// The additive rollup totals for the overview window.
struct RollAgg {
    requests: i64,
    errors: i64,
    estimated_requests: i64,
    cache_hits: i64,
    tok_in: i64,
    tok_cached: i64,
    tok_cache_creation: i64,
    tok_reasoning: i64,
    tok_out: i64,
    cost: f64,
    cache_savings: f64,
    tps_sum: f64,
    tps_count: i64,
    legacy_p95: HashMap<String, f64>,
    hist: HashMap<String, Hist>,
}

/// Port of _BucketSum — every member adds except tps_max, a maximum on both
/// sides, which is maxed (AUDIT #150: summing two maxima reports a
/// throughput that never occurred).
#[derive(Debug, Clone, Default)]
struct BucketAgg {
    tok_in: i64,
    tok_cached: i64,
    tok_cache_creation: i64,
    tok_reasoning: i64,
    tok_out: i64,
    tps_sum: f64,
    tps_count: i64,
    tps_max: f64,
    req_count: i64,
}

impl BucketAgg {
    fn from_row(r: &LogRow) -> Result<Self, sqlx::Error> {
        Ok(BucketAgg {
            tok_in: r.opt_int(1)?.unwrap_or(0),
            tok_cached: r.opt_int(2)?.unwrap_or(0),
            tok_cache_creation: r.opt_int(3)?.unwrap_or(0),
            tok_reasoning: r.opt_int(4)?.unwrap_or(0),
            tok_out: r.opt_int(5)?.unwrap_or(0),
            tps_sum: r.opt_real(6)?.unwrap_or(0.0),
            tps_count: r.opt_int(7)?.unwrap_or(0),
            tps_max: r.opt_real(8)?.unwrap_or(0.0),
            req_count: r.opt_int(9)?.unwrap_or(0),
        })
    }

    fn merge(a: &BucketAgg, b: &BucketAgg) -> BucketAgg {
        BucketAgg {
            tok_in: a.tok_in + b.tok_in,
            tok_cached: a.tok_cached + b.tok_cached,
            tok_cache_creation: a.tok_cache_creation + b.tok_cache_creation,
            tok_reasoning: a.tok_reasoning + b.tok_reasoning,
            tok_out: a.tok_out + b.tok_out,
            tps_sum: a.tps_sum + b.tps_sum,
            tps_count: a.tps_count + b.tps_count,
            tps_max: a.tps_max.max(b.tps_max),
            req_count: a.req_count + b.req_count,
        }
    }
}

fn zero_overview(minutes: i64) -> Map<String, Value> {
    let now = now_epoch_s();
    let mut m = Map::new();
    m.insert("window_minutes".into(), Value::from(minutes));
    m.insert("generated_at".into(), num(now));
    m.insert("requests".into(), Value::from(0));
    m.insert("errors".into(), Value::from(0));
    m.insert("error_rate".into(), num(0.0));
    m.insert("requests_per_minute".into(), num(0.0));
    m.insert("tok_in".into(), Value::from(0));
    m.insert("tok_cached".into(), Value::from(0));
    m.insert("tok_cache_creation".into(), Value::from(0));
    m.insert("tok_reasoning".into(), Value::from(0));
    m.insert("tok_out".into(), Value::from(0));
    m.insert("estimated_requests".into(), Value::from(0));
    m.insert("cache_hits".into(), Value::from(0));
    m.insert("cache_hit_rate".into(), num(0.0));
    m.insert("tps_avg".into(), num(0.0));
    m.insert("tps_p95".into(), num(0.0));
    m.insert("tps_sample_ratio".into(), num(0.0));
    m.insert("ttft_p95_ms".into(), num(0.0));
    m.insert("ttft_sample_ratio".into(), num(0.0));
    m.insert("latency_p95_ms".into(), num(0.0));
    m.insert("cost".into(), num(0.0));
    m.insert("cache_savings".into(), num(0.0));
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::LogStream;
    use serde_json::json;

    async fn sink() -> DBSink {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        let s = DBSink::new(LogDb::sqlite(pool));
        s.startup().await.expect("startup");
        s
    }

    fn evt(ts: f64) -> LogEvent {
        let mut e = LogEvent::new(LogStream::Request, ts);
        e.request_id = format!("r-{ts}");
        e.key_id = "k1".into();
        e.key_alias = "alias".into();
        e.model_group = "g".into();
        e.provider = "openai".into();
        e.tok_in = 100;
        e.tok_cached = 20;
        e.tok_out = 50;
        e.cost = 0.01;
        e.tps = 12.5;
        e.ttft_ms = 220.0;
        e.was_stream = true;
        e.cache_hit = true;
        e.attempts = vec![json!({
            "status": "ok", "deployment": "g/retro-gpt",
            "model_id": "retro-gpt", "provider": "openai"
        })
        .as_object()
        .unwrap()
        .clone()];
        e
    }

    #[test]
    fn slash_tail_rules() {
        assert_eq!(
            slash_tails("openrouter/anthropic/claude-sonnet-4"),
            vec![
                "openrouter/anthropic/claude-sonnet-4",
                "anthropic/claude-sonnet-4",
                "claude-sonnet-4"
            ]
        );
        assert!(shares_model_tail(
            "claude-sonnet-4",
            "anthropic/claude-sonnet-4"
        ));
        assert!(shares_model_tail(
            "openrouter/anthropic/claude-sonnet-4",
            "anthropic/claude-sonnet-4"
        ));
        // whole-segment boundaries: a bare suffix never matches mid-path
        assert!(!shares_model_tail("vendor/ox-alpha", "stealth/ox-alpha"));
        // ...but a bare id IS a slash-tail of the provider-prefixed one, which
        // is the case the bare price key relies on.
        assert!(shares_model_tail("ox-alpha", "stealth/ox-alpha"));
    }

    #[test]
    fn hist_encoding_round_trips_and_merges() {
        let mut series: HashMap<String, Hist> = HashMap::new();
        let mut h = Hist::new();
        hist::add_value(&mut h, 10.0);
        hist::add_value(&mut h, 20.0);
        series.insert("tps".into(), h);
        let enc = encode_hists(&series, None);
        let decoded = decode_hists(Some(&enc));
        assert_eq!(decoded["tps"].len(), 2);
        // merge with existing keeps both sides' samples
        let merged = decode_hists(Some(&encode_hists(&series, Some(&decoded))));
        let total: i64 = merged["tps"].values().sum();
        assert_eq!(total, 4);
        assert!(decode_hists(None).is_empty());
        assert!(decode_hists(Some("")).is_empty());
        assert!(decode_hists(Some("not json")).is_empty());
    }

    #[test]
    fn serving_attempt_picks_the_last_2xx() {
        let att = r#"[{"status": "http_500"}, {"status": "ok", "deployment": "g/m", "model_id": "m", "provider": "p"}, {"status": "encode_error"}]"#;
        let s = serving_attempt(Some(att), None).unwrap();
        assert_eq!(s["model_id"], "m");
        // string statuses only; the integer form is fixture-only
        assert!(is_2xx(Some(&Value::String("ok_after_refresh".into()))));
        assert!(!is_2xx(Some(&Value::Bool(true))));
        assert!(is_2xx(Some(&json!(200))));
        assert!(!is_2xx(Some(&json!(404.0))));
        // Tail matching on whole segments, in both directions: a price
        // registered under a longer provider-prefixed path still applies to
        // the shorter recorded id.
        assert!(serving_attempt(Some(att), Some("m")).is_some());
        assert!(serving_attempt(Some(att), Some("g/m")).is_some());
        assert!(serving_attempt(Some(att), Some("vendor/m")).is_some());
        // ... but a DIFFERENT leading segment is a different model.
        let coll = r#"[{"status": "ok", "model_id": "stealth/ox-alpha"}]"#;
        assert!(serving_attempt(Some(coll), Some("vendor/ox-alpha")).is_none());
        assert!(serving_attempt(Some("junk"), None).is_none());
    }

    #[test]
    fn model_id_recovery_prefers_the_exact_group_prefix() {
        let a = json!({"deployment": "minimax/minimax-m3/MiniMax-M3"})
            .as_object()
            .unwrap()
            .clone();
        // slash-bearing group strips exactly
        assert_eq!(
            model_id_from_attempt(&a, Some("minimax/minimax-m3")),
            "MiniMax-M3"
        );
        // unknown group falls back to the first-segment strip
        assert_eq!(model_id_from_attempt(&a, None), "minimax-m3/MiniMax-M3");
        let b = json!({"deployment": "bare-model"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(model_id_from_attempt(&b, Some("g")), "bare-model");
    }

    #[tokio::test]
    async fn write_and_read_requests_roundtrip() {
        let s = sink().await;
        let mut e1 = evt(1000.0);
        e1.request_body = Some(json!({"q": 1}));
        let mut e2 = evt(2000.0);
        e2.translation_warnings = vec!["dropped strict".into()];
        s.write_requests(&[e1, e2]).await.expect("write");

        let rows = s.read_requests(10, None, 0, 0).await.expect("read");
        assert_eq!(rows.len(), 2);
        let newest = &rows[0];
        assert_eq!(newest["request_id"], "r-2000");
        assert_eq!(newest["stream"], "request");
        assert_eq!(newest["was_stream"], json!(true));
        assert_eq!(newest["cache_hit"], json!(true));
        assert_eq!(
            newest["attempts"],
            json!([{"status": "ok", "deployment": "g/retro-gpt", "model_id": "retro-gpt", "provider": "openai"}])
        );
        assert_eq!(newest["request_body"], json!(null));
        assert_eq!(rows[1]["request_body"], json!({"q": 1}));
        // Translation warnings ride the row that recorded them: e2 is the
        // NEWEST row (ts 2000) and lands at index 0.
        assert_eq!(newest["translation_warnings"], json!(["dropped strict"]));
        assert_eq!(rows[1]["translation_warnings"], json!([]));
        // key order: stored columns first, appended fields last
        let keys: Vec<&String> = rows[0].keys().collect();
        assert_eq!(keys[0], "ts");
        assert_eq!(keys.last().unwrap().as_str(), "diff");
        assert_eq!(keys.len(), 36);

        // empty key scope: no rows, no leak
        assert!(s
            .read_requests(10, Some(&[]), 0, 0)
            .await
            .unwrap()
            .is_empty());

        let by_id = s.read_request_by_id("r-1000", None).await.unwrap().unwrap();
        assert_eq!(by_id["usage_estimated"], json!(false));
        assert!(s
            .read_request_by_id("r-1000", Some(&[]))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn audit_roundtrip_shape() {
        let s = sink().await;
        let mut e = LogEvent::new(LogStream::Audit, 5.0);
        e.actor = "admin".into();
        e.action = "update".into();
        e.target = "key-1".into();
        e.diff.insert("max_budget".into(), json!(10));
        s.write_audit(&e).await.expect("write");
        let rows = s.read_audit(10).await.expect("read");
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r["actor"], "admin");
        assert_eq!(r["stream"], "audit");
        assert_eq!(r["diff"], json!({"max_budget": 10}));
        assert_eq!(r["status"], json!(200));
        assert_eq!(r.keys().count(), 36);
        assert_eq!(s.audit_log_count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn rollup_prune_keeps_totals_and_is_idempotent() {
        let s = sink().await;
        let old = now_epoch_s() - 3.0 * 86400.0;
        let batch: Vec<LogEvent> = (0..3).map(|i| evt(old + i as f64)).collect();
        s.write_requests(&batch).await.expect("old rows");
        s.write_requests(&[evt(now_epoch_s())])
            .await
            .expect("new row");

        let deleted = s.prune_old_requests(1).await.expect("prune");
        assert_eq!(deleted, 3);
        assert!(!s.dirty(), "a successful pass clears the dirty flag");
        // the overview still counts all four: 3 rolled up + 1 raw
        let ov = s.read_overview(0, None).await.expect("overview");
        assert_eq!(ov["requests"], json!(4));
        assert_eq!(ov["tok_in"], json!(400));
        // only the raw new row remains as detail
        let rows = s.read_requests(10, None, 0, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        // idempotent: nothing older remains
        assert_eq!(s.prune_old_requests(1).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn log_cap_uses_the_id_tiebreak_at_same_ts() {
        let s = sink().await;
        let ts = now_epoch_s();
        let batch: Vec<LogEvent> = (0..5).map(|_| evt(ts)).collect();
        s.write_requests(&batch).await.expect("write");
        let deleted = s.enforce_log_cap(3).await.expect("cap");
        assert_eq!(deleted, 2, "same-ts boundary trims exactly to the cap");
        assert_eq!(s.read_requests(10, None, 0, 0).await.unwrap().len(), 3);
        assert_eq!(
            s.read_overview(0, None).await.unwrap()["requests"],
            json!(5)
        );
    }

    #[tokio::test]
    async fn sweep_lock_take_release_and_stale_reclaim() {
        let s = sink().await;
        assert!(s
            .acquire_sweep_lock("log_retention", STALE_LOCK_S)
            .await
            .unwrap());
        assert!(
            !s.acquire_sweep_lock("log_retention", STALE_LOCK_S)
                .await
                .unwrap(),
            "a live sibling holds the row"
        );
        s.release_sweep_lock("log_retention").await.unwrap();
        assert!(s
            .acquire_sweep_lock("log_retention", STALE_LOCK_S)
            .await
            .unwrap());
        s.release_sweep_lock("log_retention").await.unwrap();
        // a crashed holder leaves a stale row, reclaimed by its age
        s.db()
            .execute(
                "INSERT INTO sweep_locks (name, ts) VALUES (:n, :ts)",
                &[
                    ("n", Val::text("log_retention")),
                    ("ts", Val::real(now_epoch_s() - 1000.0)),
                ],
            )
            .await
            .unwrap();
        assert!(s
            .acquire_sweep_lock("log_retention", STALE_LOCK_S)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn overview_and_timeseries_shapes() {
        let s = sink().await;
        // empty key scope: zero aggregate, same 22-key shape
        let zero = s.read_overview(60, Some(&[])).await.unwrap();
        assert_eq!(zero["requests"], json!(0));
        assert_eq!(zero.keys().count(), 22);
        assert_eq!(zero["window_minutes"], json!(60));

        s.write_requests(&[evt(now_epoch_s())]).await.unwrap();
        let ov = s.read_overview(60, None).await.unwrap();
        assert_eq!(ov["requests"], json!(1));
        assert_eq!(ov["cache_hit_rate"], json!(1.0));
        assert!(ov["tps_p95"].as_f64().unwrap() > 0.0);

        // empty scope keeps the fixed-grid bucket shape (AUDIT #86)
        let ts = s
            .read_timeseries(60, "tokens", 10, Some(&[]))
            .await
            .unwrap();
        let buckets = ts["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 10, "n_buckets = 10*60/60");
        assert_eq!(
            buckets[0],
            json!({"t": buckets[0]["t"], "tok_in": 0, "tok_cached": 0,
                   "tok_cache_creation": 0, "tok_reasoning": 0, "tok_out": 0})
        );

        let ts = s.read_timeseries(60, "tps", 10, None).await.unwrap();
        assert_eq!(ts["buckets"].as_array().unwrap().len(), 10);
        assert!(matches!(
            s.read_timeseries(60, "bogus", 10, None).await,
            Err(SinkError::UnsupportedMetric(_))
        ));
    }

    #[tokio::test]
    async fn reprice_updates_raw_rows_once() {
        let s = sink().await;
        let mut e = evt(now_epoch_s());
        e.cost = 0.0; // logged unpriced
                      // `write_requests` takes the event by value; keep what the row id
                      // needs before the move.
        let ts = e.ts;
        s.write_requests(&[e]).await.expect("write");
        let rate = |p: &str| -> Option<RateEntry> {
            (p == "openai").then_some(RateEntry {
                input_cost_per_token: 0.01,
                output_cost_per_token: 0.02,
                cache_read_input_cost_per_token: Some(0.005),
                cache_creation_input_cost_per_token: None,
            })
        };
        let deltas = s
            .reprice_unpriced_history("retro-gpt", &rate, &|_, _| true)
            .await
            .expect("reprice");
        // includes_cached=true: uncached prompt 100-20=80
        // 80*0.01 + 20*0.005 + 50*0.02 = 1.9
        assert!((deltas["k1"] - 1.9).abs() < 1e-6, "got {deltas:?}");
        let row = s
            .read_request_by_id(&format!("r-{}", ts), None)
            .await
            .unwrap()
            .unwrap();
        let cost = row["cost"].as_f64().unwrap();
        assert!((cost - 1.9).abs() < 1e-6, "cost repriced, got {cost}");
        // idempotent: nothing unpriced remains
        let again = s
            .reprice_unpriced_history("retro-gpt", &rate, &|_, _| true)
            .await
            .unwrap();
        assert!(again.is_empty());
    }

    #[tokio::test]
    async fn write_fails_when_the_database_is_gone() {
        let s = sink().await;
        if let LogDb::Sqlite(p) = s.db() {
            p.close().await;
        }
        assert!(
            s.write_requests(&[evt(1.0)]).await.is_err(),
            "0 rowwise written: the original error propagates"
        );
    }
}

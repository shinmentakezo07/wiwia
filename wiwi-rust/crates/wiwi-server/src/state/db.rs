//! DB connection helpers: URL normalization (Neon pooler handling), pool
//! sizing, and small row/view utilities.

use super::*;

/// Open the configured database (`sqlite:...` or `postgres://...`).
pub async fn open_db(url: &str) -> Result<Db, String> {
    open_db_with_pool(url, 10, 0, 0.0).await
}

/// Open the database with explicit Postgres pool sizing/recycle settings
/// (Python `pool_size=max(1, ...)`, `max_overflow=max(0, ...)`,
/// `pool_recycle=db_pool_recycle_s`). SQLite pool behavior is unchanged.
pub async fn open_db_with_pool(
    url: &str,
    pool_size: i64,
    max_overflow: i64,
    pool_recycle_s: f64,
) -> Result<Db, String> {
    let normalized = normalize_db_url(url);
    if normalized.starts_with("postgres") {
        let opts = pg_options(&normalized)?;
        let host = opts.get_host().to_string();
        let mut builder = sqlx::postgres::PgPoolOptions::new()
            .max_connections((pool_size.max(1) + max_overflow.max(0)) as u32)
            // A serverless Postgres (Neon's default is scale-to-zero) drops
            // every connection while suspended and takes a moment to wake on
            // the first one, so a handshake can outlast a tight acquire
            // budget. 60s is still far below any request timeout.
            .acquire_timeout(std::time::Duration::from_secs(60));
        if pool_recycle_s.is_finite() && pool_recycle_s > 0.0 {
            builder =
                builder.max_lifetime(Some(std::time::Duration::from_secs_f64(pool_recycle_s)));
        }
        let pool = builder
            .connect_with(opts)
            .await
            .map_err(|e| format!("cannot connect to PostgreSQL at {host}: {e}"))?;
        Ok(Db::postgres(pool))
    } else {
        let path = normalized.strip_prefix("sqlite:").unwrap_or(&normalized);
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(opts)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Db::sqlite(pool))
    }
}

/// Normalize a `DATABASE_URL` into the spelling sqlx parses.
///
/// Every driver this project has used hands out its own prefix: SQLAlchemy's
/// `sqlite+aiosqlite:///` and `postgresql+asyncpg://`, plain `postgres://` or
/// `postgresql://`, and the `+psycopg` variants. Surrounding whitespace is
/// dropped first — a connection string pasted out of a dashboard very often
/// carries a trailing newline, and sqlx reports that as a malformed URL, which
/// reads like a credentials problem.
pub fn normalize_db_url(url: &str) -> String {
    let mut out = url
        .trim()
        .replace("sqlite+aiosqlite:///", "sqlite:")
        .replace("sqlite:///", "sqlite:");
    for scheme in [
        "postgresql+asyncpg://",
        "postgresql+psycopg2://",
        "postgresql+psycopg://",
    ] {
        if let Some(rest) = out.strip_prefix(scheme) {
            out = format!("postgres://{rest}");
        }
    }
    out
}

/// Postgres connect options tuned for the managed providers people point this
/// gateway at (Neon, Supabase, Railway, Fly).
///
/// * PgBouncer in transaction mode — every `*-pooler` host Neon publishes, and
///   any URL carrying `pgbouncer=true` — cannot carry server-side prepared
///   statements across transactions. sqlx keeps a per-connection statement
///   cache by default, so the second query on a pooled connection fails with
///   `prepared statement "sqlx_s_1" does not exist`. Turning that cache off is
///   the supported fix: queries become unnamed/extended-protocol one-shots.
/// * `sslmode=require` (what Neon prints) is honoured as-is: sqlx's `Require`
///   means "TLS, no certificate verification", which is exactly the contract
///   libpq's `require` has. With no `sslmode` the default is `prefer`, which
///   still negotiates TLS first, so a managed Postgres works either way and a
///   plain local/containerised one falls back to plaintext.
/// * Unrecognized parameters (`channel_binding=require`, `pgbouncer=true`) are
///   ignored by sqlx's URL parser with a warning, so a copy-pasted string is
///   usable verbatim.
pub fn pg_options(url: &str) -> Result<sqlx::postgres::PgConnectOptions, String> {
    let opts: sqlx::postgres::PgConnectOptions = url
        .parse()
        .map_err(|e| format!("invalid Postgres DATABASE_URL: {e}"))?;
    let pooled = pooled_endpoint(url, opts.get_host());
    // `application_name` shows up in pg_stat_activity, which is how an operator
    // on a shared/managed cluster tells this gateway's connections apart.
    let opts = opts.application_name("wiwi");
    Ok(if pooled {
        opts.statement_cache_capacity(0)
    } else {
        opts
    })
}

/// Is this a PgBouncer (transaction-pooled) endpoint?
///
/// Neon publishes one endpoint per project with a `-pooler` hostname;
/// Supabase's pooler host instead carries a `.pooler.` segment (e.g.
/// `aws-0-eu-central-1.pooler.supabase.com`); Railway appends
/// `?pgbouncer=true` to the direct host. Kept separate from [`pg_options`]
/// because it is the one part of the decision a test can observe — sqlx 0.8
/// exposes no getter for the statement cache.
fn pooled_endpoint(url: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host.contains("-pooler") || host.contains(".pooler.") || url.contains("pgbouncer=true")
}

/// Map a stored key row's JSON into the live pool's `ProviderKey`.
pub fn provider_key_from_row(row: &Value) -> Option<ProviderKey> {
    let label = row["label"].as_str()?.to_string();
    let secret = row["secret"].as_str()?.to_string();
    Some(ProviderKey::new(
        label,
        secret,
        row["weight"].as_i64().unwrap_or(1),
        row["enabled"].as_bool().unwrap_or(true),
    ))
}

/// Build a JSON provider card for `/admin/providers`.
pub fn provider_view(acct: &ProviderAccount) -> Value {
    acct.to_json()
}

/// SQLite/PG-agnostic "does this row exist" helper used by admin mutations.
pub async fn row_exists(db: &Db, table: &str, key_col: &str, key: &str) -> bool {
    let sql = format!("SELECT 1 FROM {table} WHERE {key_col} = :k");
    matches!(
        db.fetch_optional(&sql, &[("k", SqlVal::text(key))]).await,
        Ok(Some(_))
    )
}

/// Unused-import guard for `Row` (the trait must stay in scope for the
/// dynamic readers above).
#[allow(dead_code)]
fn _row_trait_in_scope(rows: &[sqlx::sqlite::SqliteRow]) -> Option<i64> {
    rows.first().and_then(|r| r.try_get::<i64, _>(0).ok())
}

#[cfg(test)]
mod tests {
    use super::{normalize_db_url, pg_options, pooled_endpoint};

    /// The endpoint classification, asserted directly — sqlx 0.8 has no getter
    /// for the statement-cache capacity, so this is the observable half and the
    /// wiring below is checked through `Debug` as a last resort.
    #[test]
    fn pooler_endpoints_are_recognized_by_host_or_flag() {
        for (host, url, pooled) in [
            (
                "ep-x-pooler.us-east-2.aws.neon.tech",
                "postgres://h/db",
                true,
            ),
            ("ep-x.us-east-2.aws.neon.tech", "postgres://h/db", false),
            (
                "aws-0-eu-central-1.pooler.supabase.com",
                "postgres://h/db",
                true,
            ),
            ("db.example.com", "postgres://h/db?pgbouncer=true", true),
            ("db.example.com", "postgres://h/db?sslmode=require", false),
            ("127.0.0.1", "postgres://h/db", false),
        ] {
            assert_eq!(pooled_endpoint(url, host), pooled, "host={host} url={url}");
        }
    }

    /// The exact shape Neon hands out: TLS required, channel binding required,
    /// and (on the pooled endpoint) a `-pooler` host. sqlx understands
    /// `sslmode`, ignores `channel_binding` with a warning, and would otherwise
    /// cache prepared statements that PgBouncer cannot honour.
    #[test]
    fn neon_url_parses_and_disables_statement_cache_on_pooler() {
        let direct = "postgresql://wiwi:pw@ep-cool-name-123456.us-east-2.aws.neon.tech/neondb?sslmode=require&channel_binding=require";
        let opts = pg_options(&normalize_db_url(direct)).expect("neon url parses");
        assert_eq!(
            opts.get_host(),
            "ep-cool-name-123456.us-east-2.aws.neon.tech"
        );
        // `PgSslMode` has no `PartialEq` in sqlx 0.8, so match on it.
        assert!(matches!(
            opts.get_ssl_mode(),
            sqlx::postgres::PgSslMode::Require
        ));
        assert_eq!(opts.get_application_name(), Some("wiwi"));
        // The direct endpoint keeps the cache; only PgBouncer needs it off.
        assert!(
            !format!("{opts:?}").contains("statement_cache_capacity: 0"),
            "a direct endpoint must keep sqlx's statement cache"
        );

        let pooled = "postgresql://wiwi:pw@ep-cool-name-123456-pooler.us-east-2.aws.neon.tech/neondb?sslmode=require";
        let opts = pg_options(&normalize_db_url(pooled)).expect("pooled neon url parses");
        assert!(opts.get_host().ends_with("-pooler.us-east-2.aws.neon.tech"));
        assert!(
            format!("{opts:?}").contains("statement_cache_capacity: 0"),
            "a PgBouncer endpoint must disable the statement cache"
        );
    }

    /// `pgbouncer=true` is the same signal as a `-pooler` host (Supabase and
    /// Railway print it), and the scheme spellings SQLAlchemy hands out must
    /// all reach sqlx as `postgres://`.
    #[test]
    fn pooler_flag_and_scheme_aliases() {
        let with_flag =
            "postgres://u:p@db.example.com:6543/postgres?pgbouncer=true&sslmode=require";
        let opts = pg_options(&normalize_db_url(with_flag)).expect("pgbouncer flag parses");
        assert!(
            format!("{opts:?}").contains("statement_cache_capacity: 0"),
            "pgbouncer=true must disable the statement cache"
        );

        for scheme in [
            "postgresql+asyncpg://u:p@h:5432/db",
            "postgresql+psycopg://u:p@h:5432/db",
            "postgresql+psycopg2://u:p@h:5432/db",
            "postgresql://u:p@h:5432/db",
            "postgres://u:p@h:5432/db",
        ] {
            let normalized = normalize_db_url(scheme);
            // `open_db` branches on the `postgres` prefix, which all of these
            // satisfy; the SQLAlchemy spellings additionally lose their driver
            // suffix so sqlx parses them.
            assert!(
                normalized.starts_with("postgres"),
                "{scheme} -> {normalized}"
            );
            assert_eq!(pg_options(&normalized).unwrap().get_host(), "h");
        }
        for scheme in [
            "postgresql+asyncpg://u:p@h:5432/db",
            "postgresql+psycopg://u:p@h:5432/db",
            "postgresql+psycopg2://u:p@h:5432/db",
        ] {
            assert!(
                normalize_db_url(scheme).starts_with("postgres://"),
                "{scheme} keeps its driver suffix"
            );
        }
    }

    /// A pasted connection string usually carries the dashboard's newline.
    #[test]
    fn surrounding_whitespace_is_dropped() {
        assert_eq!(
            normalize_db_url("  postgresql+asyncpg://u:p@h:5432/db\n"),
            "postgres://u:p@h:5432/db"
        );
        // SQLite spellings survive untouched, including the 4-slash absolute
        // path the shipped Docker image uses.
        assert_eq!(
            normalize_db_url("sqlite+aiosqlite:////app/data/wiwi.db"),
            "sqlite:/app/data/wiwi.db"
        );
        assert_eq!(
            normalize_db_url("sqlite+aiosqlite:///wiwi.db"),
            "sqlite:wiwi.db"
        );
    }
}

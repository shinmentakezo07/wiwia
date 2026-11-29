//! Postgres integer-width coverage for the log-side row readers.
//!
//! `request_logs` declares `SERIAL`/`INTEGER` columns, which Postgres stores as
//! INT4, while `tok_in`/`status`/`cache_hit` are consumed as `i64` (INT8). sqlx
//! refuses that pairing — `mismatched types; Rust type Option<i64> (as SQL type
//! INT8) is not compatible with SQL type INT4` — and because every numeric read
//! funnels through `opt_num`, one INT4 column failed the whole query.
//!
//! Opt-in, because it needs a real server:
//!
//! ```text
//! WIWI_TEST_PG_URL=postgres://user:pass@host/db \
//!   cargo test -p wiwi-logging --test pg_int_widths
//! ```

use wiwi_logging::db_sink::LogDb;

fn pg_url() -> Option<String> {
    std::env::var("WIWI_TEST_PG_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
}

#[tokio::test]
async fn reads_narrow_integer_and_float_columns() {
    let Some(url) = pg_url() else {
        eprintln!("skipping: WIWI_TEST_PG_URL is unset");
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to WIWI_TEST_PG_URL");
    let db = LogDb::postgres(pool);

    db.execute("DROP TABLE IF EXISTS wiwi_log_width_probe", &[])
        .await
        .expect("drop probe table");
    // The shipped request_logs shape, trimmed to the columns that exercise the
    // width ladder: SERIAL/INTEGER are INT4, SUM() over them returns INT8.
    db.execute(
        "CREATE TABLE wiwi_log_width_probe (
           id SERIAL PRIMARY KEY,
           status INTEGER DEFAULT 200,
           tok_in INTEGER DEFAULT 0,
           ratio DOUBLE PRECISION DEFAULT 0
         )",
        &[],
    )
    .await
    .expect("create probe table");
    db.execute(
        "INSERT INTO wiwi_log_width_probe (status, tok_in, ratio)
         VALUES (200, 1234, 0.5), (429, 0, 0.0)",
        &[],
    )
    .await
    .expect("insert probe rows");

    let rows = db
        .fetch_all(
            "SELECT id, status, tok_in, ratio FROM wiwi_log_width_probe ORDER BY id",
            &[],
        )
        .await
        .expect("read probe rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].int(0).expect("SERIAL"), 1);
    assert_eq!(rows[0].int(1).expect("INTEGER status"), 200);
    assert_eq!(rows[0].int(2).expect("INTEGER tok_in"), 1234);
    assert_eq!(rows[0].real(3).expect("DOUBLE PRECISION"), 0.5);
    assert_eq!(rows[1].int(1).expect("INTEGER status"), 429);

    // A strict INT8 decode of this INT4 column is the reported failure; the
    // width ladder in `opt_num` is what turns it into a value.
    let wiwi_logging::db_sink::LogRow::Postgres(raw) = &rows[0] else {
        panic!("expected a Postgres row");
    };
    use sqlx::Row;
    let strict = raw.try_get::<Option<i64>, _>(1);
    let strict_err = strict.expect_err("INT4 must not decode as INT8");
    assert!(
        strict_err.to_string().contains("INT4"),
        "unexpected error text: {strict_err}"
    );

    let agg = db
        .fetch_all(
            "SELECT SUM(tok_in), SUM(ratio) FROM wiwi_log_width_probe",
            &[],
        )
        .await
        .expect("aggregate over INT4 and FLOAT8");
    // SUM(INT4) -> INT8, SUM(FLOAT8) -> FLOAT8: both must decode.
    assert_eq!(agg[0].int(0).expect("SUM(INT4)"), 1234);
    assert_eq!(agg[0].real(1).expect("SUM(FLOAT8)"), 0.5);

    db.execute("DROP TABLE IF EXISTS wiwi_log_width_probe", &[])
        .await
        .expect("drop probe table");
}

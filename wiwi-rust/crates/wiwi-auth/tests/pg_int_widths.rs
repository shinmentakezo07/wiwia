//! Postgres integer-width coverage for the auth-side row readers.
//!
//! Both test suites (Python's and this port's) run on SQLite, where every
//! integer is 8 bytes. That is exactly how an INT8-only decode survived review
//! and then failed on Postgres: `mismatched types; Rust type Option<i64> (as
//! SQL type INT8) is not compatible with SQL type INT4` when reading the
//! `SERIAL`/`INTEGER` columns these schemas declare.
//!
//! The test needs a real server, so it is opt-in and skipped (not failed) when
//! no URL is provided — the plain suite stays server-free:
//!
//! ```text
//! WIWI_TEST_PG_URL=postgres://user:pass@host/db \
//!   cargo test -p wiwi-auth --test pg_int_widths
//! ```

use wiwi_auth::{Db, SqlVal};

fn pg_url() -> Option<String> {
    std::env::var("WIWI_TEST_PG_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
}

#[tokio::test]
async fn reads_every_postgres_integer_width() {
    let Some(url) = pg_url() else {
        eprintln!("skipping: WIWI_TEST_PG_URL is unset");
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to WIWI_TEST_PG_URL");
    let db = Db::postgres(pool.clone());

    db.execute("DROP TABLE IF EXISTS wiwi_width_probe", &[])
        .await
        .expect("drop probe table");
    // Exactly the widths the shipped DDL produces: SERIAL and INTEGER are INT4
    // on Postgres, SMALLINT is INT2, BIGINT is INT8.
    db.execute(
        "CREATE TABLE wiwi_width_probe (
           id SERIAL PRIMARY KEY,
           small SMALLINT,
           plain INTEGER,
           big BIGINT,
           ratio DOUBLE PRECISION,
           maybe INTEGER
         )",
        &[],
    )
    .await
    .expect("create probe table");
    db.execute(
        "INSERT INTO wiwi_width_probe (small, plain, big, ratio, maybe)
         VALUES (:small, :plain, :big, :ratio, NULL)",
        &[
            ("small", SqlVal::int(7)),
            ("plain", SqlVal::int(2_000_000_000)),
            ("big", SqlVal::int(5_000_000_000)),
            ("ratio", SqlVal::real(0.25)),
        ],
    )
    .await
    .expect("insert probe row");

    let rows = db
        .fetch_all(
            "SELECT id, small, plain, big, ratio, maybe FROM wiwi_width_probe",
            &[],
        )
        .await
        .expect("read probe row");
    let r = &rows[0];

    assert_eq!(r.int(0).expect("SERIAL -> i64"), 1);
    assert_eq!(r.opt_int(1).expect("SMALLINT"), Some(7));
    assert_eq!(r.int(2).expect("INTEGER"), 2_000_000_000);
    // Beyond i32: proves the INT8 arm still wins when the column is wide.
    assert_eq!(r.int(3).expect("BIGINT"), 5_000_000_000);
    assert_eq!(r.real(4).expect("DOUBLE PRECISION"), 0.25);
    assert_eq!(r.opt_int(5).expect("nullable INTEGER"), None);
    // opt_num funnels through the same width ladder.
    assert_eq!(r.opt_num(2).expect("INTEGER as number"), Some(2e9_f64));

    // The column really is INT4, and a strict INT8 decode — exactly what this
    // crate did before the width ladder — is the reported failure. Asserting it
    // here keeps the regression pinned even if sqlx's type reporting changes.
    let wiwi_auth::DbRow::Postgres(raw) = &rows[0] else {
        panic!("expected a Postgres row");
    };
    use sqlx::Row;
    let strict = raw.try_get::<Option<i64>, _>(2);
    let strict_err = strict.expect_err("INT4 must not decode as INT8");
    assert!(
        strict_err.to_string().contains("INT4"),
        "unexpected error text: {strict_err}"
    );

    // Aggregates over INT4 come back as INT8, which the same getter handles.
    let agg = db
        .fetch_all("SELECT SUM(plain) FROM wiwi_width_probe", &[])
        .await
        .expect("sum over INT4");
    assert_eq!(agg[0].int(0).expect("SUM(INT4) -> i64"), 2_000_000_000);

    db.execute("DROP TABLE IF EXISTS wiwi_width_probe", &[])
        .await
        .expect("drop probe table");
}

#[tokio::test]
async fn a_non_numeric_column_names_its_real_type() {
    let Some(url) = pg_url() else {
        eprintln!("skipping: WIWI_TEST_PG_URL is unset");
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to WIWI_TEST_PG_URL");
    let db = Db::postgres(pool);

    // No `::text` cast here on purpose: this crate's `:name` parameter
    // translator treats `:text` as a bind parameter (the ported SQL contains no
    // Postgres casts). A bare literal is typed TEXT by the server anyway.
    let rows = db
        .fetch_all("SELECT 'not a number' AS t", &[])
        .await
        .expect("select text");
    let err = rows[0].int(0).expect_err("TEXT is not an integer");
    let msg = err.to_string();
    assert!(
        msg.contains("TEXT"),
        "error should name the column's SQL type, got: {msg}"
    );
}

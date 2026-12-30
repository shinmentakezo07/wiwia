//! Round-56 regressions — port of `tests/test_fix_round56.py`.
//!
//! Pins the request-log rollup + cap invariant: bounding raw `request_logs`
//! rows (row cap or age prune) must roll the doomed rows into
//! `request_rollups` first, so every number the dashboard reports — total
//! requests/errors, token counts, cost, cache stats, per-key scopes,
//! timeseries and retroactive repricing — is unchanged by the cap. Only
//! per-request detail is dropped.

use std::collections::HashMap;

use serde_json::{Map, Value};

use wiwi_logging::{now_epoch_s, DBSink, LogDb, RateEntry, Val};

const OVERVIEW_FIELDS: &[&str] = &[
    "requests",
    "errors",
    "tok_in",
    "tok_cached",
    "tok_out",
    "tok_reasoning",
    "tok_cache_creation",
    "cost",
    "cache_savings",
    "cache_hits",
    "estimated_requests",
];

const RETRO_ATTEMPTS: &str = r#"[{"deployment":"retro/retro-gpt","provider":"p1","status":"ok"}]"#;

async fn sink() -> DBSink {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory pool");
    let sink = DBSink::new(LogDb::sqlite(pool));
    sink.startup().await.expect("startup");
    sink
}

async fn count(sink: &DBSink, table: &str) -> i64 {
    let row = sink
        .db()
        .fetch_optional(&format!("SELECT COUNT(*) FROM {table}"), &[])
        .await
        .expect("count query")
        .expect("COUNT always returns a row");
    row.int(0).expect("count int")
}

const INSERT_ROW: &str = "INSERT INTO request_logs \
 (ts, request_id, key_id, key_alias, model_group, provider, provider_key_label, surface, \
  status, error_code, tok_in, tok_out, tok_cached, tok_reasoning, tok_cache_creation, \
  cost, cache_hit, cache_savings, tps, ttft_ms, latency_ms, was_stream, \
  response_cache_hit, usage_estimated, attempts) \
 VALUES (:ts, :request_id, :key_id, :key_alias, :model_group, :provider, \
  :provider_key_label, :surface, :status, :error_code, :tok_in, :tok_out, :tok_cached, \
  :tok_reasoning, :tok_cache_creation, :cost, :cache_hit, :cache_savings, :tps, :ttft_ms, \
  :latency_ms, :was_stream, :response_cache_hit, :usage_estimated, :attempts)";

fn row_params(i: usize, now: f64, retro: bool) -> Vec<(&'static str, Val)> {
    let g = (i % 3) as i64;
    vec![
        ("ts", Val::real(now - (i as f64) * 3600.0)),
        ("request_id", Val::text(format!("r{i}"))),
        ("key_id", Val::text(format!("k{g}"))),
        ("key_alias", Val::text(format!("a{g}"))),
        (
            "model_group",
            Val::text(if retro {
                "retro".to_string()
            } else {
                format!("m{g}")
            }),
        ),
        ("provider", Val::text(format!("p{g}"))),
        ("provider_key_label", Val::text("L")),
        ("surface", Val::text("chat")),
        (
            "status",
            Val::int(if i.is_multiple_of(7) { 500 } else { 200 }),
        ),
        ("error_code", Val::text("")),
        ("tok_in", Val::int(100 + g)),
        ("tok_out", Val::int(50 + g)),
        ("tok_cached", Val::int(10)),
        ("tok_reasoning", Val::int(5)),
        ("tok_cache_creation", Val::int(2)),
        ("cost", Val::real(if retro { 0.0 } else { 0.001 })),
        (
            "cache_hit",
            Val::int(if i.is_multiple_of(4) { 1 } else { 0 }),
        ),
        ("cache_savings", Val::real(0.0001)),
        ("tps", Val::real(40.0 + g as f64)),
        ("ttft_ms", Val::real(20.0 + g as f64)),
        ("latency_ms", Val::real(100.0 + g as f64)),
        ("was_stream", Val::int(1)),
        ("response_cache_hit", Val::int(0)),
        ("usage_estimated", Val::int(0)),
        (
            "attempts",
            Val::text(if retro { RETRO_ATTEMPTS } else { "[]" }),
        ),
    ]
}

async fn seed(sink: &DBSink, n: usize, now: f64, retro: bool) {
    let mut tx = sink.db().begin().await.expect("begin seed");
    for i in 0..n {
        let params = row_params(i, now, retro);
        tx.execute(INSERT_ROW, &params).await.expect("insert row");
    }
    tx.commit().await.expect("commit seed");
}

fn kids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

fn ts_sum(ts: &Map<String, Value>, field: &str) -> i64 {
    ts["buckets"]
        .as_array()
        .expect("buckets array")
        .iter()
        .map(|b| b[field].as_i64().expect("bucket metric int"))
        .sum()
}

#[tokio::test]
async fn cap_rolls_up_before_deleting_and_preserves_every_aggregate() {
    let s = sink().await;
    let now = now_epoch_s();
    seed(&s, 600, now, false).await;

    let before = s.read_overview(0, None).await.expect("overview");
    let before_ts = s
        .read_timeseries(86400, "tokens", 0, None)
        .await
        .expect("timeseries");
    assert_eq!(before["requests"].as_i64(), Some(600));

    let deleted = s.enforce_log_cap(100).await.expect("cap");
    assert_eq!(
        deleted, 500,
        "the cap must delete exactly the rows beyond it"
    );
    assert_eq!(count(&s, "request_logs").await, 100);
    assert!(
        count(&s, "request_rollups").await > 0,
        "the deleted rows must have been rolled up, not dropped"
    );

    let after = s.read_overview(0, None).await.expect("overview");
    let after_ts = s
        .read_timeseries(86400, "tokens", 0, None)
        .await
        .expect("timeseries");

    for field in OVERVIEW_FIELDS {
        assert_eq!(
            after.get(*field),
            before.get(*field),
            "{field} changed across the rollup: {:?} -> {:?}",
            before.get(*field),
            after.get(*field)
        );
    }
    assert_eq!(ts_sum(&after_ts, "tok_in"), ts_sum(&before_ts, "tok_in"));
}

#[tokio::test]
async fn cap_is_idempotent() {
    let s = sink().await;
    seed(&s, 300, now_epoch_s(), false).await;
    s.enforce_log_cap(100).await.expect("cap");
    let first = s.read_overview(0, None).await.expect("overview");
    let rollups_after_first = count(&s, "request_rollups").await;

    for _ in 0..3 {
        assert_eq!(
            s.enforce_log_cap(100).await.expect("cap"),
            0,
            "a table already under the cap must be a no-op"
        );
    }
    let again = s.read_overview(0, None).await.expect("overview");

    assert_eq!(again["requests"], first["requests"]);
    assert_eq!(again["tok_in"], first["tok_in"]);
    assert_eq!(count(&s, "request_rollups").await, rollups_after_first);
}

#[tokio::test]
async fn age_prune_preserves_aggregates() {
    let s = sink().await;
    seed(&s, 400, now_epoch_s(), false).await;
    let before = s.read_overview(0, None).await.expect("overview");

    let deleted = s.prune_old_requests(7).await.expect("prune");
    assert!(
        deleted > 0,
        "rows older than the retention window must be pruned"
    );
    let after = s.read_overview(0, None).await.expect("overview");

    assert_eq!(after["requests"], before["requests"]);
    assert_eq!(after["tok_in"], before["tok_in"]);
    let after_cost = after["cost"].as_f64().unwrap();
    let before_cost = before["cost"].as_f64().unwrap();
    assert!((after_cost - before_cost).abs() < 1e-9);
}

#[tokio::test]
async fn zero_disables_the_cap_and_retention() {
    let s = sink().await;
    seed(&s, 50, now_epoch_s(), false).await;
    assert_eq!(s.enforce_log_cap(0).await.expect("cap"), 0);
    assert_eq!(s.prune_old_requests(0).await.expect("prune"), 0);
    assert_eq!(count(&s, "request_logs").await, 50);
    assert_eq!(count(&s, "request_rollups").await, 0);
}

#[tokio::test]
async fn rollup_overview_respects_the_time_window() {
    let s = sink().await;
    seed(&s, 300, now_epoch_s(), false).await;
    s.enforce_log_cap(50).await.expect("cap");

    let recent = s.read_overview(60, None).await.expect("recent overview");
    let everything = s.read_overview(0, None).await.expect("all time");
    assert_eq!(everything["requests"].as_i64(), Some(300));
    assert!(
        recent["requests"].as_i64().unwrap() < everything["requests"].as_i64().unwrap(),
        "a 1-hour window must not see the whole rolled-up history"
    );
}

#[tokio::test]
async fn key_scoped_reads_include_rolled_up_rows() {
    let s = sink().await;
    seed(&s, 300, now_epoch_s(), false).await;
    let k1 = kids(&["k1"]);
    let before = s
        .read_overview(0, Some(&k1))
        .await
        .expect("scoped overview");
    s.enforce_log_cap(30).await.expect("cap");
    let after = s
        .read_overview(0, Some(&k1))
        .await
        .expect("scoped overview");
    assert_eq!(before["requests"].as_i64(), Some(100));
    assert_eq!(after["requests"].as_i64(), Some(100));
    assert_eq!(after["tok_in"], before["tok_in"]);
}

async fn seed_and_reprice(
    cap: Option<i64>,
) -> (
    Map<String, Value>,
    HashMap<String, f64>,
    Map<String, Value>,
    HashMap<String, f64>,
) {
    let s = sink().await;
    seed(&s, 300, now_epoch_s(), true).await;
    if let Some(max) = cap {
        s.enforce_log_cap(max).await.expect("cap");
    }
    let rate = |_provider: &str| -> Option<RateEntry> {
        Some(RateEntry {
            input_cost_per_token: 1e-5,
            output_cost_per_token: 2e-5,
            cache_read_input_cost_per_token: None,
            cache_creation_input_cost_per_token: None,
        })
    };
    // Python derives this as `not speaks_messages(provider_type, model_id)`;
    // the fixture's provider "p1" is not a Messages provider, so cached tokens
    // are included in `tok_in` (uncached prompt = tok_in - tok_cached).
    let includes_cached = |_provider: &str, _model: &str| true;
    let before = s.read_overview(0, None).await.expect("overview");
    let deltas = s
        .reprice_unpriced_history("retro-gpt", &rate, &includes_cached)
        .await
        .expect("first reprice");
    let after = s.read_overview(0, None).await.expect("overview");
    let again = s
        .reprice_unpriced_history("retro-gpt", &rate, &includes_cached)
        .await
        .expect("second reprice");
    (before, deltas, after, again)
}

#[tokio::test]
async fn reprice_reaches_rolled_up_rows() {
    let (_, full_deltas, _, _) = seed_and_reprice(None).await;
    let (before, capped_deltas, after, again) = seed_and_reprice(Some(50)).await;

    assert_eq!(before["cost"].as_f64(), Some(0.0));
    assert!(
        !capped_deltas.is_empty(),
        "repricing must report a spend delta"
    );
    let full_sum: f64 = full_deltas.values().sum();
    let capped_sum: f64 = capped_deltas.values().sum();
    assert!(
        (capped_sum - full_sum).abs() <= 1e-6 * full_sum.abs().max(1.0),
        "repricing a capped table must recover the same spend as an uncapped one: \
         {capped_sum} vs {full_sum}"
    );
    let after_cost = after["cost"].as_f64().unwrap();
    assert!(
        (after_cost - full_sum).abs() < 1e-9,
        "the true-up must land in the overview: {after_cost} vs {full_sum}"
    );
    assert_eq!(after["requests"], before["requests"]);
    let again_sum: f64 = again.values().sum();
    assert_eq!(again_sum, 0.0, "a second reprice must be a no-op");
}

struct Snap {
    ov_all: Map<String, Value>,
    ov_1h: Map<String, Value>,
    ov_7d: Map<String, Value>,
    ts_all: Map<String, Value>,
    ts_1h: Map<String, Value>,
    k0: Map<String, Value>,
    k1: Map<String, Value>,
    k0_ts: Map<String, Value>,
}

async fn snap(s: &DBSink, k0: &[String], k1: &[String]) -> Snap {
    Snap {
        ov_all: s.read_overview(0, None).await.expect("ov_all"),
        ov_1h: s.read_overview(60, None).await.expect("ov_1h"),
        ov_7d: s.read_overview(10080, None).await.expect("ov_7d"),
        ts_all: s
            .read_timeseries(86400, "tokens", 0, None)
            .await
            .expect("ts_all"),
        ts_1h: s
            .read_timeseries(60, "tokens", 60, None)
            .await
            .expect("ts_1h"),
        k0: s.read_overview(0, Some(k0)).await.expect("k0"),
        k1: s.read_overview(0, Some(k1)).await.expect("k1"),
        k0_ts: s
            .read_timeseries(86400, "tokens", 0, Some(k0))
            .await
            .expect("k0_ts"),
    }
}

#[tokio::test]
async fn every_stats_surface_survives_the_cap() {
    let s = sink().await;
    seed(&s, 3000, now_epoch_s(), false).await;
    let k0 = kids(&["k0"]);
    let k1 = kids(&["k1"]);

    let before = snap(&s, &k0, &k1).await;
    s.enforce_log_cap(500).await.expect("cap");
    let after = snap(&s, &k0, &k1).await;

    for (name, b, a) in [
        ("ov_all", &before.ov_all, &after.ov_all),
        ("ov_1h", &before.ov_1h, &after.ov_1h),
        ("ov_7d", &before.ov_7d, &after.ov_7d),
        ("k0", &before.k0, &after.k0),
        ("k1", &before.k1, &after.k1),
    ] {
        for f in OVERVIEW_FIELDS {
            assert_eq!(
                a.get(*f),
                b.get(*f),
                "{name}.{f} changed across the cap: {:?} -> {:?}",
                b.get(*f),
                a.get(*f)
            );
        }
    }
    for (name, b, a) in [
        ("ts_all", &before.ts_all, &after.ts_all),
        ("ts_1h", &before.ts_1h, &after.ts_1h),
        ("k0_ts", &before.k0_ts, &after.k0_ts),
    ] {
        for f in [
            "tok_in",
            "tok_cached",
            "tok_out",
            "tok_reasoning",
            "tok_cache_creation",
        ] {
            assert_eq!(ts_sum(a, f), ts_sum(b, f), "{name}.{f} changed");
        }
    }
}

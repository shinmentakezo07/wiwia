//! End-to-end tests for the non-streaming response cache and singleflight
//! wiring (AUDIT #728) — cache hit vs bypass, id rebasing, admin stats and
//! invalidation, SWR stale serving + background refresh, and singleflight
//! coalescing.
//!
//! Drives a real axum app (over TCP, so headers and connection behaviour are
//! the live ones) against a real in-process HTTP upstream that counts calls.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::routing::post;
use axum::{Json, Router};
use reqwest::Method;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

const MASTER: &str = "sk-wiwi-master-cache";

fn unique_db(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "wiwi-cache-{}-{}-{nanos}.db",
        tag,
        std::process::id()
    ));
    path.to_string_lossy().into_owned()
}

struct Upstream {
    port: u16,
    calls: Arc<AtomicUsize>,
}

/// A minimal OpenAI-shaped upstream that answers every completion with
/// "hello from upstream" after `delay_ms`, counting the calls it serves.
async fn spawn_upstream(delay_ms: u64) -> Upstream {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = calls.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls = calls2.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Json(json!({
                    "id": "chatcmpl-upstream",
                    "object": "chat.completion",
                    "created": 1700000000i64,
                    "model": "gpt-4o",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "hello from upstream"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Upstream { port, calls }
}

fn config(upstream_port: u16, extra: &str, db: &str) -> String {
    format!(
        "providers:
  - name: p1
    provider: openai
    base_url: http://127.0.0.1:{upstream_port}/v1
    keys: [{{label: a, key: 'sk-test-key-abcdef123456'}}]
model_list:
  - model_name: gpt-4o
    wiwi_params: {{provider: p1, model: gpt-4o}}
general_settings:
  master_key: '{MASTER}'
  database_url: '{db}'
{extra}"
    )
}

async fn serve_app(raw: &str) -> SocketAddr {
    let config = wiwi_config::load_config_from_string(raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    let app = create_app(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

fn chat_body(extra: Value) -> Value {
    let mut m = json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "hi"}],
    });
    for (k, v) in extra.as_object().unwrap() {
        m[k] = v.clone();
    }
    m
}

async fn chat(
    addr: SocketAddr,
    body: &Value,
    headers: &[(&str, &str)],
) -> (u16, reqwest::header::HeaderMap, Value) {
    let client = reqwest::Client::new();
    let mut req = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .bearer_auth(MASTER)
        .json(body);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.expect("request completes");
    let status = resp.status().as_u16();
    let hdrs = resp.headers().clone();
    let json: Value = resp.json().await.expect("json body");
    (status, hdrs, json)
}

async fn admin(
    addr: SocketAddr,
    method: Method,
    path: &str,
    query: &[(&str, &str)],
) -> (u16, Value) {
    let client = reqwest::Client::new();
    let resp = client
        .request(method, format!("http://{addr}{path}"))
        .bearer_auth(MASTER)
        .query(query)
        .send()
        .await
        .expect("admin request");
    let status = resp.status().as_u16();
    let json: Value = resp.json().await.expect("json body");
    (status, json)
}

fn cache_header(h: &reqwest::header::HeaderMap) -> Option<&str> {
    h.get("x-wiwi-cache").and_then(|v| v.to_str().ok())
}

fn sf_header(h: &reqwest::header::HeaderMap) -> Option<&str> {
    h.get("x-wiwi-singleflight").and_then(|v| v.to_str().ok())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_is_off_by_default_and_reports_disabled_stats() {
    let up = spawn_upstream(0).await;
    let addr = serve_app(&config(up.port, "", &unique_db("off"))).await;
    let body = chat_body(json!({}));

    let (st1, h1, _) = chat(addr, &body, &[]).await;
    let (st2, h2, _) = chat(addr, &body, &[]).await;
    assert_eq!((st1, st2), (200, 200));
    assert!(cache_header(&h1).is_none());
    assert!(cache_header(&h2).is_none());
    assert_eq!(up.calls.load(Ordering::SeqCst), 2);

    let (st, stats) = admin(addr, Method::GET, "/admin/cache/stats", &[]).await;
    assert_eq!(st, 200);
    assert_eq!(stats["enabled"], false);
    assert_eq!(stats["backend"], "none");
    assert!(stats["stats"].is_null());
    assert_eq!(stats["singleflight"]["enabled"], false);

    // Scope validation runs even when caching is disabled.
    let (st, _) = admin(addr, Method::POST, "/admin/cache/invalidate", &[]).await;
    assert_eq!(st, 400);
    let (st, v) = admin(
        addr,
        Method::POST,
        "/admin/cache/invalidate",
        &[("all", "true")],
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(v["enabled"], false);
    assert_eq!(v["invalidated"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_deterministic_requests_hit_the_cache_and_bypass_skips_it() {
    let up = spawn_upstream(0).await;
    let addr = serve_app(&config(
        up.port,
        "cache_settings:\n  enabled: true\n",
        &unique_db("hit"),
    ))
    .await;
    let body = chat_body(json!({}));

    let (st1, h1, j1) = chat(addr, &body, &[]).await;
    assert_eq!(st1, 200);
    assert!(cache_header(&h1).is_none(), "first request is a miss");
    assert_eq!(
        j1["choices"][0]["message"]["content"],
        "hello from upstream"
    );
    assert_eq!(up.calls.load(Ordering::SeqCst), 1);

    let (st2, h2, j2) = chat(addr, &body, &[]).await;
    assert_eq!(st2, 200);
    assert_eq!(cache_header(&h2), Some("HIT"));
    assert_eq!(
        j2["choices"][0]["message"]["content"],
        "hello from upstream"
    );
    // The body id and header request id are rebased onto THIS request.
    let rid2 = h2.get("x-wiwi-request-id").unwrap().to_str().unwrap();
    assert_eq!(j2["id"], format!("chatcmpl-{rid2}"));
    assert_ne!(j1["id"], j2["id"]);
    assert_eq!(
        up.calls.load(Ordering::SeqCst),
        1,
        "a cache hit must never reach the upstream"
    );

    // Non-0/false bypass values skip the lookup and dispatch upstream.
    let (st3, h3, _) = chat(addr, &body, &[("x-wiwi-no-cache", "1")]).await;
    assert_eq!(st3, 200);
    assert!(cache_header(&h3).is_none());
    assert_eq!(up.calls.load(Ordering::SeqCst), 2);

    let (_, stats) = admin(addr, Method::GET, "/admin/cache/stats", &[]).await;
    assert_eq!(stats["enabled"], true);
    assert_eq!(stats["backend"], "memory");
    assert_eq!(stats["stats"]["hits"], 1);
    assert_eq!(
        stats["stats"]["stores"], 1,
        "a bypassed request does not overwrite the cache entry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_deterministic_temperature_is_not_cached() {
    let up = spawn_upstream(0).await;
    let addr = serve_app(&config(
        up.port,
        "cache_settings:\n  enabled: true\n",
        &unique_db("temp"),
    ))
    .await;
    let body = chat_body(json!({"temperature": 0.7}));
    for _ in 0..2 {
        let (st, h, _) = chat(addr, &body, &[]).await;
        assert_eq!(st, 200);
        assert!(cache_header(&h).is_none());
    }
    assert_eq!(up.calls.load(Ordering::SeqCst), 2);
    let (_, stats) = admin(addr, Method::GET, "/admin/cache/stats", &[]).await;
    assert_eq!(stats["stats"]["stores"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_invalidate_purges_by_model_tag_and_all() {
    let up = spawn_upstream(0).await;
    let addr = serve_app(&config(
        up.port,
        "cache_settings:\n  enabled: true\n",
        &unique_db("inv"),
    ))
    .await;
    let body = chat_body(json!({}));

    chat(addr, &body, &[]).await;
    let (_, h, _) = chat(addr, &body, &[]).await;
    assert_eq!(cache_header(&h), Some("HIT"));

    // model=<name> invalidates entries tagged model:<name>.
    let (st, v) = admin(
        addr,
        Method::POST,
        "/admin/cache/invalidate",
        &[("model", "gpt-4o")],
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(v["enabled"], true);
    assert_eq!(v["backend"], "memory");
    assert_eq!(v["scope"], "model:gpt-4o");
    assert_eq!(v["invalidated"], 1);

    let (_, h, _) = chat(addr, &body, &[]).await;
    assert!(cache_header(&h).is_none(), "purged entry must miss");
    assert_eq!(up.calls.load(Ordering::SeqCst), 2);

    // all=true clears everything cached.
    let (_, v) = admin(
        addr,
        Method::POST,
        "/admin/cache/invalidate",
        &[("all", "true")],
    )
    .await;
    assert_eq!(v["invalidated"], 1);
    assert_eq!(v["scope"], "all");

    // Missing scope is a 400 when enabled too.
    let (st, _) = admin(addr, Method::POST, "/admin/cache/invalidate", &[]).await;
    assert_eq!(st, 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_entry_is_served_and_refreshed_once_in_the_background() {
    let up = spawn_upstream(0).await;
    let addr = serve_app(&config(
        up.port,
        "cache_settings:\n  enabled: true\n  ttl_s: 0.4\n  stale_grace_s: 10.0\n",
        &unique_db("swr"),
    ))
    .await;
    let body = chat_body(json!({}));

    chat(addr, &body, &[]).await; // miss -> fill (1 upstream call)
    tokio::time::sleep(Duration::from_millis(600)).await; // past 0.4s TTL, inside grace

    let (st, h, _) = chat(addr, &body, &[]).await;
    assert_eq!(st, 200);
    assert_eq!(cache_header(&h), Some("STALE"));

    // Exactly one background refresh runs; subsequent stale requests while it
    // runs do not start another one.
    let deadline = Instant::now() + Duration::from_secs(5);
    while up.calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(up.calls.load(Ordering::SeqCst), 2);

    // Once stored, subsequent requests serve the fresh entry (HIT).
    let mut saw_hit = false;
    for _ in 0..100 {
        let (_, h, _) = chat(addr, &body, &[]).await;
        if cache_header(&h) == Some("HIT") {
            saw_hit = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_hit, "the background refresh repopulates the entry");
    assert_eq!(up.calls.load(Ordering::SeqCst), 2);

    let (_, stats) = admin(addr, Method::GET, "/admin/cache/stats", &[]).await;
    // `stale_hits` is per-serve (Python parity: every stale serve counts),
    // so a poll landing between the refresh's upstream call and its store
    // is legitimately served STALE again — only the serve asserted above is
    // guaranteed (AUDIT #806: `== 1` here was racy under cargo's parallel
    // harness).
    assert!(
        stats["stats"]["stale_hits"].as_u64().unwrap_or(0) >= 1,
        "the STALE serve must be recorded"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn singleflight_coalesces_concurrent_identical_requests() {
    let up = spawn_upstream(300).await;
    let extra = "cache_settings:\n  enabled: false\nwiwi_settings:\n  singleflight_enabled: true\n";
    let addr = serve_app(&config(up.port, extra, &unique_db("sf"))).await;
    let body = chat_body(json!({}));

    let ((st1, h1, j1), (st2, h2, j2)) =
        tokio::join!(chat(addr, &body, &[]), chat(addr, &body, &[]));
    assert_eq!((st1, st2), (200, 200));
    let flags = [sf_header(&h1), sf_header(&h2)];
    let joined_count = flags.iter().filter(|f| **f == Some("JOINED")).count();
    assert_eq!(
        joined_count, 1,
        "one request leads and the other joins: {flags:?}"
    );
    assert_eq!(up.calls.load(Ordering::SeqCst), 1);

    // The joiner gets the leader's content but its own rebased request id.
    let (joiner_j, leader_j, leader_h, joiner_h) = if sf_header(&h2) == Some("JOINED") {
        (&j2, &j1, &h1, &h2)
    } else {
        (&j1, &j2, &h2, &h1)
    };
    assert_eq!(
        joiner_j["choices"][0]["message"]["content"],
        leader_j["choices"][0]["message"]["content"]
    );
    let joiner_id = joiner_h.get("x-wiwi-request-id").unwrap().to_str().unwrap();
    assert_eq!(joiner_j["id"], format!("chatcmpl-{joiner_id}"));
    assert_ne!(
        leader_h.get("x-wiwi-request-id"),
        joiner_h.get("x-wiwi-request-id")
    );

    // With cache disabled, singleflight only coalesces overlap: a later
    // identical request goes upstream again.
    let (_, h3, _) = chat(addr, &body, &[]).await;
    assert!(sf_header(&h3).is_none());
    assert_eq!(up.calls.load(Ordering::SeqCst), 2);

    let (_, stats) = admin(addr, Method::GET, "/admin/cache/stats", &[]).await;
    assert_eq!(stats["singleflight"]["enabled"], true);
    assert_eq!(stats["singleflight"]["leaders"], 2);
    assert_eq!(stats["singleflight"]["joined"], 1);
    assert_eq!(stats["singleflight"]["active_flights"], 0);
}

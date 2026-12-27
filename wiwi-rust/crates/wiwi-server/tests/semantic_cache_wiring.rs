//! End-to-end tests for the opt-in semantic cache wiring and the cache
//! observability additions (`/health.response_cache`, Prometheus cache
//! metrics, singleflight `joined` counter).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

const MASTER: &str = "sk-wiwi-master-semantic";

fn unique_db(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "sqlite:{}/wiwi-sem-{}-{}-{nanos}.db",
        std::env::temp_dir().display(),
        tag,
        std::process::id()
    )
}

async fn spawn_app(raw: &str) -> (SocketAddr, Arc<AppState>) {
    let config = wiwi_config::load_config_from_string(raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    let app = create_app(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, state)
}

/// Chat + embeddings upstreams on one port (different paths). Embeddings map:
/// prompts containing "alpha" -> [1, 0]; "beta" -> [0.99, 0.05]; else [0, 1].
async fn spawn_combined_upstream() -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let emb_calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/chat/completions", {
            let cc = chat_calls.clone();
            post(move || {
                let cc = cc.clone();
                async move {
                    cc.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "id": "chatcmpl-upstream",
                        "object": "chat.completion",
                        "created": 1700000000i64,
                        "model": "gpt-4o",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "the canonical answer"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
                    }))
                }
            })
        })
        .route("/v1/embeddings", {
            let ec = emb_calls.clone();
            post(move |Json(body): Json<Value>| {
                let ec = ec.clone();
                async move {
                    ec.fetch_add(1, Ordering::SeqCst);
                    let text = body["input"].as_str().unwrap_or("");
                    let vec = if text.contains("alpha") {
                        vec![1.0, 0.0]
                    } else if text.contains("beta") {
                        vec![0.99, 0.05]
                    } else {
                        vec![0.0, 1.0]
                    };
                    Json(json!({"data": [{"embedding": vec}]}))
                }
            })
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, chat_calls, emb_calls)
}

fn yaml(port: u16, cache_block: &str, tag: &str) -> String {
    format!(
        "providers:
  - name: p1
    provider: openai
    base_url: http://127.0.0.1:{port}/v1
    keys: [{{label: a, key: 'sk-test-key-abcdef123456'}}]
model_list:
  - model_name: gpt-4o
    wiwi_params: {{provider: p1, model: gpt-4o}}
general_settings:
  master_key: '{MASTER}'
  database_url: '{}'
router_settings:
  prometheus_enabled: true
cache_settings:
{cache_block}",
        unique_db(tag),
    )
}

async fn ask(
    addr: SocketAddr,
    text: &str,
    headers: &[(&str, &str)],
) -> (u16, reqwest::header::HeaderMap, Value) {
    let client = reqwest::Client::new();
    let mut req = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .bearer_auth(MASTER)
        .json(&json!({
            "model": "gpt-4o", "temperature": 0,
            "messages": [{"role": "user", "content": text}],
        }));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.unwrap();
    let st = resp.status().as_u16();
    let h = resp.headers().clone();
    let j: Value = resp.json().await.unwrap();
    (st, h, j)
}

async fn get_json(addr: SocketAddr, path: &str, auth: bool) -> (u16, Value, String) {
    let client = reqwest::Client::new();
    let mut req = client.get(format!("http://{addr}{path}"));
    if auth {
        req = req.bearer_auth(MASTER);
    }
    let r = req.send().await.unwrap();
    let st = r.status().as_u16();
    let ct = r
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if ct.contains("json") {
        let j = r.json().await.unwrap();
        (st, j, ct)
    } else {
        let t = r.text().await.unwrap();
        (st, Value::String(t), ct)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_cache_serves_paraphrase_rebases_id_and_respects_bypass() {
    let (port, chat_calls, emb_calls) = spawn_combined_upstream().await;
    let cache_block = "  enabled: true\n  ttl_s: 300.0\n  semantic_enabled: true\n  semantic_threshold: 0.95\n  semantic_base_url: http://127.0.0.1:PORT/v1\n  semantic_api_key: sk-emb\n  semantic_embedding_model: emb-1\n";
    let cache_block = cache_block.replace("PORT", &port.to_string());
    let (addr, state) = spawn_app(&yaml(port, &cache_block, "sem")).await;
    assert!(state.semantic_cache.is_some(), "semantic cache enabled");

    let (st1, h1, j1) = ask(addr, "alpha question", &[]).await;
    assert_eq!(st1, 200);
    assert!(h1.get("x-wiwi-cache").is_none(), "first ask is a miss");

    let (st2, h2, j2) = ask(addr, "beta paraphrase of alpha", &[]).await;
    assert_eq!(st2, 200);
    assert_eq!(h2.get("x-wiwi-cache").unwrap(), "SEMANTIC");
    assert_eq!(
        j2["choices"][0]["message"]["content"],
        j1["choices"][0]["message"]["content"]
    );
    assert_ne!(j1["id"], j2["id"], "served body id is rebased");
    let rid2 = h2.get("x-wiwi-request-id").unwrap().to_str().unwrap();
    assert!(j2["id"].as_str().unwrap().ends_with(rid2));
    assert_eq!(
        chat_calls.load(Ordering::SeqCst),
        1,
        "paraphrase must be served without calling chat upstream"
    );

    // Unrelated prompt misses semantic and hits upstream.
    let (st3, h3, _) = ask(addr, "gamma unrelated topic", &[]).await;
    assert_eq!(st3, 200);
    assert!(h3.get("x-wiwi-cache").is_none());
    assert_eq!(chat_calls.load(Ordering::SeqCst), 2);

    // Bypass header skips semantic lookup too.
    let emb_before = emb_calls.load(Ordering::SeqCst);
    let (_, hb, _) = ask(
        addr,
        "beta paraphrase of alpha",
        &[("x-wiwi-no-cache", "1")],
    )
    .await;
    assert!(hb.get("x-wiwi-cache").is_none());
    assert_eq!(
        emb_calls.load(Ordering::SeqCst),
        emb_before,
        "no embed call on bypass"
    );

    // /admin/cache/stats carries real semantic counters.
    let (sst, stats, _) = get_json(addr, "/admin/cache/stats", true).await;
    assert_eq!(sst, 200);
    assert_eq!(stats["semantic"]["enabled"], true);
    assert!(stats["semantic"]["hits"].as_u64().unwrap() >= 1);
    assert!(stats["semantic"]["indexed"].as_u64().unwrap() >= 2);

    // /health surfaces response_cache health.
    let (_, health, _) = get_json(addr, "/health", false).await;
    assert_eq!(health["response_cache"]["enabled"], true);
    assert_eq!(health["response_cache"]["backend"], "memory");
    assert_eq!(health["response_cache"]["degraded"], false);
    assert!(health["response_cache"]["hits"].is_number());

    // Prometheus metrics include both backend and semantic series.
    let (mst, mbody, _) = get_json(addr, "/metrics", true).await;
    assert_eq!(mst, 200);
    let text = mbody.as_str().unwrap();
    assert!(
        text.contains("wiwi_response_cache_backend_lookups_total"),
        "{text}"
    );
    assert!(
        text.contains("wiwi_semantic_cache_lookups_total{result=\"hit\"}"),
        "{text}"
    );
    assert!(text.contains("# TYPE wiwi_semantic_cache_indexed gauge"));

    // Any invalidation clears the semantic index (even a non-matching tag,
    // matching Python's clear_index() on every invalidate call).
    let client = reqwest::Client::new();
    let r = client
        .post(format!("http://{addr}/admin/cache/invalidate"))
        .bearer_auth(MASTER)
        .query(&[("tag", "nonexistent-tag")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let (_, stats2, _) = get_json(addr, "/admin/cache/stats", true).await;
    assert_eq!(stats2["semantic"]["indexed"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_config_guards_match_python() {
    // semantic_enabled without cache_settings.enabled -> disabled + warning.
    let (port, _, _) = spawn_combined_upstream().await;
    let blk = "  enabled: false\n  semantic_enabled: true\n  semantic_base_url: http://127.0.0.1:1\n  semantic_api_key: k\n  semantic_embedding_model: m\n";
    let (addr, state) = spawn_app(&yaml(port, blk, "guard1")).await;
    assert!(state.semantic_cache.is_none());
    let (_, health, _) = get_json(addr, "/health", false).await;
    assert_eq!(health["response_cache"]["enabled"], false);

    // Missing embedder config -> disabled.
    let blk2 =
        "  enabled: true\n  semantic_enabled: true\n  semantic_base_url: http://127.0.0.1:1\n";
    let (_, state2) = spawn_app(&yaml(port, blk2, "guard2")).await;
    assert!(state2.semantic_cache.is_none());
    let (_, stats, _) = get_json(addr, "/admin/cache/stats", true).await;
    assert_eq!(stats["semantic"]["enabled"], false);
}

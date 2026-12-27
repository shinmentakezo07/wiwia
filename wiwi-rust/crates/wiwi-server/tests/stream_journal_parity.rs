//! Parity tests for live stream journal record/replay/ownership and OTLP
//! request spans (`wiwi/server/app.py` journal helpers, `_stream_response`
//! `_emit`/`_teardown_tail`, and `run_chat_like` telemetry seams).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use axum::body::{to_bytes, Body};
use axum::extract::State as AxumState;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tower::ServiceExt;

use wiwi_auth::CreateKeyParams;
use wiwi_core::telemetry::Tracer;
use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

const MASTER: &str = "sk-master-journal-parity";

/// Serializes tests in this binary so global `Tracer` state never races and
/// journal directories never overlap.
static TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

struct MockUpstream {
    calls: AtomicUsize,
}

async fn spawn_mock_llm() -> (u16, Arc<MockUpstream>) {
    let up = Arc::new(MockUpstream {
        calls: AtomicUsize::new(0),
    });
    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat))
        .with_state(up.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, up)
}

async fn mock_chat(
    AxumState(up): AxumState<Arc<MockUpstream>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    up.calls.fetch_add(1, Ordering::SeqCst);
    let user_text = body
        .get("messages")
        .and_then(|m| m.as_array())
        .and_then(|arr| arr.last())
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("hi")
        .to_string();

    if headers.get("x-test-fail-429").is_some() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "7")],
            axum::Json(json!({
                "error": {"message": "upstream said slow down", "type": "rate_limit_error"}
            })),
        )
            .into_response();
    }

    if body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        let mut sse = String::new();
        for delta in [
            json!({"role": "assistant", "content": format!("alpha-{user_text}")}),
            json!({"content": format!("beta-{user_text}")}),
            json!({"content": format!("gamma-{user_text}")}),
        ] {
            let chunk = json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "gpt-4o",
                "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
            });
            sse.push_str(&format!("data: {}\n\n", chunk));
        }
        let finish = json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 9, "total_tokens": 14}
        });
        sse.push_str(&format!("data: {}\n\n", finish));
        sse.push_str("data: [DONE]\n\n");
        ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
    } else {
        axum::Json(json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": format!("non-stream-{user_text}")},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        }))
        .into_response()
    }
}

fn unique_dir(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wiwi-sj-parity-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_string_lossy().into_owned()
}

async fn build_state(
    tag: &str,
    llm_port: u16,
    journal_enabled: bool,
    extra_yaml: &str,
) -> Arc<AppState> {
    let dir = unique_dir(tag);
    let db = format!("{dir}/state.db");
    let raw = format!(
        "providers:\n  - name: p1\n    provider: openai\n    base_url: http://127.0.0.1:{llm_port}/v1\n    keys: [{{label: a, key: 'sk-upstream-key-123456'}}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {{provider: p1, model: gpt-4o}}\ngeneral_settings:\n  master_key: '{MASTER}'\n  database_url: '{db}'\nrouter_settings:\n  stream_journal_enabled: {journal_enabled}\n  stream_journal_dir: '{dir}/journals'\n  stream_event_ids: true\n{extra_yaml}"
    );
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    state
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 16 << 20).await.expect("body");
    (status, headers, bytes.to_vec())
}

fn chat_req(bearer: &str, body: Value, extra: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn chat_body(prompt: &str, stream: bool) -> Value {
    json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": prompt}],
        "stream": stream,
    })
}

/// Parse `(id, frame_text)` for every non-empty SSE block carrying `id:`.
fn parse_id_frames(raw: &[u8]) -> Vec<(i64, String)> {
    let text = String::from_utf8_lossy(raw);
    text.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .filter_map(|block| {
            let line = block.lines().find(|l| l.starts_with("id: "))?;
            let id = line[4..].trim().parse::<i64>().ok()?;
            Some((id, block.to_string()))
        })
        .collect()
}

#[tokio::test]
async fn non_stream_with_journal_enabled_returns_200_without_trace_id_when_untraced() {
    let _guard = TEST_LOCK.lock().await;
    Tracer::global().shutdown(1.0);
    let (port, up) = spawn_mock_llm().await;
    let state = build_state("nonstream", port, true, "").await;
    let app = create_app(state.clone());

    let (status, headers, body) =
        send(&app, chat_req(MASTER, chat_body("hello-world", false), &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("x-wiwi-trace-id").is_none());
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v["choices"][0]["message"]["content"],
        json!("non-stream-hello-world")
    );
    assert_eq!(up.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stream_journals_frames_and_replays_after_cursor_without_upstream_call() {
    let _guard = TEST_LOCK.lock().await;
    Tracer::global().shutdown(1.0);
    let (port, up) = spawn_mock_llm().await;
    let state = build_state("replay", port, true, "").await;
    let app = create_app(state.clone());

    let (status, headers, body) =
        send(&app, chat_req(MASTER, chat_body("original", true), &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("content-type").unwrap(), "text/event-stream");
    assert_eq!(headers.get("cache-control").unwrap(), "no-cache");
    assert_eq!(headers.get("x-accel-buffering").unwrap(), "no");
    // Python's live stream sets no `x-wiwi-stream-id` / `x-wiwi-stream-replay`.
    assert!(headers.get("x-wiwi-stream-id").is_none());
    assert!(headers.get("x-wiwi-stream-replay").is_none());
    let stream_id = headers
        .get("x-wiwi-request-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let frames = parse_id_frames(&body);
    assert!(
        frames.len() >= 4,
        "expected multiple SSE frames, got {}",
        frames.len()
    );
    let ids: Vec<i64> = frames.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, (1..=frames.len() as i64).collect::<Vec<_>>());
    assert!(String::from_utf8_lossy(&body).contains("alpha-original"));

    // Journal finished cleanly and owner was recorded on disk.
    assert!(state.journals.path_for(&stream_id).exists());
    assert_eq!(
        state.journals.owner_of(&stream_id).as_deref(),
        Some("master")
    );
    assert!(state.journals.is_complete(&stream_id));

    // Replay from cursor 2: only frames with id > 2, identical payloads,
    // `x-wiwi-stream-replay` set, and zero upstream dispatches.
    let calls_before = up.calls.load(Ordering::SeqCst);
    let (rstatus, rheaders, rbody) = send(
        &app,
        chat_req(
            MASTER,
            chat_body("original", true),
            &[("x-wiwi-stream-id", &stream_id), ("Last-Event-ID", "2")],
        ),
    )
    .await;
    assert_eq!(rstatus, StatusCode::OK);
    assert_eq!(
        rheaders
            .get("x-wiwi-stream-replay")
            .and_then(|v| v.to_str().ok()),
        Some(stream_id.as_str())
    );
    assert_eq!(rheaders.get("x-accel-buffering").unwrap(), "no");
    let rframes = parse_id_frames(&rbody);
    let expected_tail: Vec<(i64, String)> =
        frames.iter().filter(|(id, _)| *id > 2).cloned().collect();
    assert_eq!(rframes, expected_tail);
    assert_eq!(up.calls.load(Ordering::SeqCst), calls_before);

    // Tolerant `Last-Event-ID` parsing: non-integer falls back to 0 and
    // replays from the first frame.
    let (_, _, rbody_all) = send(
        &app,
        chat_req(
            MASTER,
            chat_body("original", true),
            &[
                ("x-wiwi-stream-id", &stream_id),
                ("Last-Event-ID", "not-a-number"),
            ],
        ),
    )
    .await;
    assert_eq!(parse_id_frames(&rbody_all), frames);
    assert_eq!(up.calls.load(Ordering::SeqCst), calls_before);
}

#[tokio::test]
async fn foreign_key_cannot_replay_another_keys_journal() {
    let _guard = TEST_LOCK.lock().await;
    Tracer::global().shutdown(1.0);
    let (port, _up) = spawn_mock_llm().await;
    let state = build_state("owner", port, true, "").await;
    let app = create_app(state.clone());

    let auth = state.auth.read().await.clone().unwrap();
    let (_kid_a, _) = auth
        .create_key(CreateKeyParams {
            alias: "tenant-a".into(),
            models: None,
            max_budget: None,
            rpm: None,
            tpm: None,
            ttl_seconds: None,
            custom_key: Some("sk-tenant-a-key-00000001".into()),
            owner_id: None,
            priority: None,
        })
        .await
        .unwrap();
    let (_kid_b, _) = auth
        .create_key(CreateKeyParams {
            alias: "tenant-b".into(),
            models: None,
            max_budget: None,
            rpm: None,
            tpm: None,
            ttl_seconds: None,
            custom_key: Some("sk-tenant-b-key-00000002".into()),
            owner_id: None,
            priority: None,
        })
        .await
        .unwrap();

    let (status, headers, body) = send(
        &app,
        chat_req(
            "sk-tenant-a-key-00000001",
            chat_body("tenant-a-secret", true),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let stream_a = headers
        .get("x-wiwi-request-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(String::from_utf8_lossy(&body).contains("alpha-tenant-a-secret"));
    let owner_a = state.journals.owner_of(&stream_a).expect("owner recorded");
    assert_ne!(owner_a, "master");

    // Python's exact cross-owner behavior (`app.py:2696-2705`, `2807-2812`):
    // `owner_ok` is false for key B, so the replay gate MISSES and falls through
    // to a normal upstream dispatch under B's own request id — key A's frames
    // are never served and the `x-wiwi-stream-replay` header is absent.
    let (bstatus, bheaders, bbody) = send(
        &app,
        chat_req(
            "sk-tenant-b-key-00000002",
            chat_body("tenant-b-own", true),
            &[("x-wiwi-stream-id", &stream_a), ("Last-Event-ID", "0")],
        ),
    )
    .await;
    assert_eq!(bstatus, StatusCode::OK);
    assert!(bheaders.get("x-wiwi-stream-replay").is_none());
    assert_ne!(
        bheaders.get("x-wiwi-request-id").unwrap(),
        &headers.get("x-wiwi-request-id").unwrap()
    );
    let btext = String::from_utf8_lossy(&bbody);
    assert!(
        btext.contains("tenant-b-own"),
        "B gets its own upstream turn: {btext}"
    );
    assert!(
        !btext.contains("alpha-tenant-a-secret"),
        "no cross-tenant leak"
    );

    // Also verify owner A itself CAN replay when authenticated as A.
    let (astatus, aheaders, abody) = send(
        &app,
        chat_req(
            "sk-tenant-a-key-00000001",
            chat_body("tenant-a-secret", true),
            &[("x-wiwi-stream-id", &stream_a), ("Last-Event-ID", "0")],
        ),
    )
    .await;
    assert_eq!(astatus, StatusCode::OK);
    assert_eq!(
        aheaders
            .get("x-wiwi-stream-replay")
            .and_then(|v| v.to_str().ok()),
        Some(stream_a.as_str())
    );
    assert!(String::from_utf8_lossy(&abody).contains("alpha-tenant-a-secret"));
}

#[tokio::test]
async fn stream_connect_error_preserves_classified_status_instead_of_502() {
    let _guard = TEST_LOCK.lock().await;
    Tracer::global().shutdown(1.0);
    let app400 = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::BAD_REQUEST,
                axum::Json(
                    json!({"error": {"message": "bad param", "type": "invalid_request_error"}}),
                ),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p400 = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app400).await;
    });
    let st = build_state("connfail400", p400, true, "").await;
    let app = create_app(st.clone());
    let (s, h, b) = send(&app, chat_req(MASTER, chat_body("x", true), &[])).await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "body: {}",
        String::from_utf8_lossy(&b)
    );
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["error"]["type"], json!("invalid_request_error"));
    let rid = h
        .get("x-wiwi-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert!(
        !st.journals.is_active(rid),
        "failed connect journal abandoned"
    );
}

#[tokio::test]
async fn tracing_emits_trace_id_header_and_request_and_upstream_spans() {
    let _guard = TEST_LOCK.lock().await;
    Tracer::global().shutdown(1.0);

    let received = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let received2 = received.clone();
    let collector = Router::new().route(
        "/v1/traces",
        post(move |body: axum::body::Bytes| {
            let received = received2.clone();
            async move {
                received.lock().unwrap().push(body.to_vec());
                StatusCode::OK
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cport = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, collector).await;
    });

    let (llm_port, _up) = spawn_mock_llm().await;
    let extra = format!(
        "telemetry:\n  enabled: true\n  endpoint: http://127.0.0.1:{cport}/v1/traces\n  sample_ratio: 1.0\n  export_timeout_s: 3.0\n"
    );
    let state = build_state("tracing", llm_port, true, &extra).await;
    Tracer::global().configure(&state.config.read().await.telemetry.clone());
    let app = create_app(state);

    let (status, headers, _) =
        send(&app, chat_req(MASTER, chat_body("trace-me", false), &[])).await;
    assert_eq!(status, StatusCode::OK);
    let tid = headers
        .get("x-wiwi-trace-id")
        .and_then(|v| v.to_str().ok())
        .expect("x-wiwi-trace-id on traced response")
        .to_string();
    assert_eq!(tid.len(), 32, "32-hex trace id, got {tid}");
    assert!(tid
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

    // Error responses also carry the trace id (Python `_err` spec §4).
    let (estatus, eheaders, _) = send(
        &app,
        chat_req(
            MASTER,
            json!({"model": "no-such-model", "messages": [{"role": "user", "content": "x"}]}),
            &[],
        ),
    )
    .await;
    assert_eq!(estatus, StatusCode::NOT_FOUND);
    let etid = eheaders
        .get("x-wiwi-trace-id")
        .and_then(|v| v.to_str().ok())
        .expect("x-wiwi-trace-id on traced error response");
    assert_eq!(etid.len(), 32);
    assert_ne!(etid, tid);

    let flushed = Tracer::global().force_flush(3000).await;
    assert!(flushed, "force_flush completes");

    let bodies = received.lock().unwrap();
    assert!(!bodies.is_empty(), "collector received OTLP POSTs");
    let mut all = Vec::new();
    for b in bodies.iter() {
        all.extend_from_slice(b);
    }
    assert!(String::from_utf8_lossy(&all).contains("wiwi.request"));
    assert!(String::from_utf8_lossy(&all).contains("wiwi.upstream"));
    let raw_tid = hex::decode(&tid).unwrap();
    let has_raw = all.windows(raw_tid.len()).any(|w| w == raw_tid.as_slice());
    let has_hex = String::from_utf8_lossy(&all).contains(&tid);
    assert!(
        has_raw || has_hex,
        "exported spans share the response trace_id"
    );

    drop(bodies);
    Tracer::global().shutdown(1.0);
}

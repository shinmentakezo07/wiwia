//! Gateway & request-pipeline parity regressions (`wiwi/core/gateway.py` and
//! `wiwi/server/app.py`): pre-connect vs in-band stream errors, Retry-After and
//! reservation refunds, force_mapping response model, warning headers, core
//! token estimation on count_tokens, and streamed spend-log capture.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::State as AxumState;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::Router as AxumRouter;
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use wiwi_auth::CreateKeyParams;
use wiwi_context::{RequestContext, Surface};
use wiwi_logging::events::{LogEvent, LogStream};
use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

const MASTER: &str = "sk-master-gateway-gap";

#[derive(Clone, Debug)]
enum MockBehavior {
    JsonOk,
    Http429RetryAfter(u64),
    SseText(&'static str),
    SseMidError,
    SseAnthropicError,
}

async fn spawn_mock(initial: MockBehavior) -> (u16, Arc<Mutex<MockBehavior>>) {
    let shared = Arc::new(Mutex::new(initial));
    let app = AxumRouter::new()
        .fallback(mock_handler)
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, shared)
}

async fn mock_handler(
    AxumState(behavior): AxumState<Arc<Mutex<MockBehavior>>>,
    _body: Bytes,
) -> Response {
    let b = behavior.lock().unwrap().clone();
    match b {
        MockBehavior::JsonOk => axum::Json(json!({
            "id": "chatcmpl-gap",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "upstream-model-x",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok-answer"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        }))
        .into_response(),
        MockBehavior::Http429RetryAfter(ra) => {
            let mut resp = axum::Json(json!({
                "error": {"message": "upstream said slow down", "type": "rate_limit_error"}
            }))
            .into_response();
            *resp.status_mut() = StatusCode::TOO_MANY_REQUESTS;
            resp.headers_mut().insert(
                header::RETRY_AFTER,
                ra.to_string().parse().unwrap(),
            );
            resp
        }
        MockBehavior::SseText(text) => {
            let sse = format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({
                    "id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "gpt-test",
                    "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
                }),
                json!({
                    "id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "gpt-test",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 6, "completion_tokens": 4}
                })
            );
            ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        }
        MockBehavior::SseMidError => {
            let sse = format!(
                "data: {}\n\ndata: {{\"error\":{{\"message\":\"mid stream exploded\",\"type\":\"api_error\"}}}}\n\n",
                json!({
                    "id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "gpt-test",
                    "choices": [{"index": 0, "delta": {"content": "before-error"}, "finish_reason": null}]
                })
            );
            ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        }
        MockBehavior::SseAnthropicError => {
            let sse = concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"usage\":{\"input_tokens\":4,\"output_tokens\":1}}}\n\n",
                "event: error\n",
                "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"anthropic overloaded\"}}\n\n"
            );
            ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        }
    }
}

fn unique_dir(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("wiwi-gw-gap-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_string_lossy().into_owned()
}

async fn build_state(
    tag: &str,
    port: u16,
    provider_kind: &str,
    model_name: &str,
    upstream_model: &str,
    extra_yaml: &str,
) -> Arc<AppState> {
    let dir = unique_dir(tag);
    let db = format!("{dir}/state.db");
    let raw = format!(
        "providers:\n  - name: p1\n    provider: {provider_kind}\n    base_url: http://127.0.0.1:{port}/v1\n    keys: [{{label: a, key: 'sk-upstream-gap-key'}}]\nmodel_list:\n  - model_name: {model_name}\n    wiwi_params: {{provider: p1, model: {upstream_model}}}\ngeneral_settings:\n  master_key: '{MASTER}'\n  database_url: '{db}'\nrouter_settings:\n  num_retries: 0\n  stream_journal_enabled: true\n  stream_journal_dir: '{dir}/journals'\n{extra_yaml}"
    );
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    state
}

async fn send(
    app: &Router,
    uri: &str,
    body: Value,
    bearer: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let req = b.body(Body::from(body.to_string())).unwrap();
    let resp = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 16 << 20).await.expect("body");
    (status, headers, bytes.to_vec())
}

async fn find_log(state: &AppState, pred: impl Fn(&LogEvent) -> bool) -> LogEvent {
    // The SSE ring holds lightweight copies (bodies stripped); status/error
    // fields and error messages are retained.
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let ring = state.logs.sse.replay(LogStream::Request, 0).await;
            if let Some((_, evt)) = ring.into_iter().find(|(_, e)| pred(e)) {
                return evt;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("expected request log event arrives")
}

async fn find_response_body_row(state: &AppState, req_id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Some(sink) = state.logs.db_sink() {
                if let Ok(Some(row)) = sink.read_request_by_id(req_id, None).await {
                    if let Some(rb) = row.get("response_body").filter(|v| !v.is_null()) {
                        return rb.clone();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("persisted log row with response_body arrives")
}

#[tokio::test]
async fn preconnect_stream_429_is_json_with_retry_after_and_refunds_rpm_slot() {
    let (port, shared) = spawn_mock(MockBehavior::Http429RetryAfter(11)).await;
    let state = build_state("preconn-429", port, "openai", "gpt-4o", "gpt-test", "").await;
    let app = create_app(state.clone());

    // Virtual key with rpm=1: a second request in the same window succeeds ONLY
    // if the failed first stream's rate-limit reservation was released.
    let vk = "sk-vk-gap-rpm-one-0123456789";
    let auth = state.auth.read().await.clone().unwrap();
    auth.create_key(CreateKeyParams {
        alias: "rpm-one".into(),
        models: None,
        max_budget: None,
        rpm: Some(json!(1)),
        tpm: None,
        ttl_seconds: None,
        custom_key: Some(vk.into()),
        owner_id: None,
        priority: None,
    })
    .await
    .expect("create virtual key");

    let (status, headers, body) = send(
        &app,
        "/v1/chat/completions",
        json!({"model": "gpt-4o", "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
        vk,
        &[],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "{:?}",
        String::from_utf8_lossy(&body)
    );
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.starts_with("application/json"),
        "expected JSON error, got {ct}"
    );
    assert_eq!(
        headers
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("11"),
        "Retry-After window from upstream 429 must be preserved"
    );
    assert!(headers.get("x-wiwi-request-id").is_some());
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], json!("rate_limit_error"));
    let req_id = headers["x-wiwi-request-id"].to_str().unwrap().to_string();
    assert!(
        !state.journals.is_active(&req_id) && !state.journals.is_complete(&req_id),
        "pre-connect failure must abandon the journal without completing it"
    );
    let evt = find_log(&state, |e| e.status == 429).await;
    assert_eq!(evt.error_code, "rate_limit_error");

    // Second request on the same rpm=1 key in the same minute is NOT 429.
    *shared.lock().unwrap() = MockBehavior::JsonOk;
    let (status2, headers2, body2) = send(
        &app,
        "/v1/chat/completions",
        json!({"model": "gpt-4o", "stream": false, "messages": [{"role": "user", "content": "again"}]}),
        vk,
        &[],
    )
    .await;
    // The upstream 429 may still cool the upstream key (503 from router), but
    // a leaked admission RPM/TPM reservation would return 429 from limiter.
    assert_ne!(
        status2,
        StatusCode::TOO_MANY_REQUESTS,
        "admission RPM reservation from failed stream leaked: {}",
        String::from_utf8_lossy(&body2)
    );
    assert!(status2 == StatusCode::OK || status2 == StatusCode::SERVICE_UNAVAILABLE);
    assert!(headers2.get(header::RETRY_AFTER).is_none());
}

#[tokio::test]
async fn pump_stream_error_is_inband_sse_200_and_logs_502_with_message() {
    let (port, _shared) = spawn_mock(MockBehavior::SseMidError).await;
    let state = build_state(
        "inband-err",
        port,
        "openai",
        "gpt-4o",
        "gpt-test",
        "wiwi_settings:\n  store_prompts_in_spend_logs: true\n",
    )
    .await;
    let app = create_app(state.clone());

    let (status, headers, body) = send(
        &app,
        "/v1/chat/completions",
        json!({"model": "gpt-4o", "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
        MASTER,
        &[],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "in-band pump error must stream over HTTP 200"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let sse = String::from_utf8_lossy(&body);
    assert!(
        sse.contains("before-error"),
        "partial content streamed: {sse}"
    );
    assert!(
        sse.contains("mid stream exploded"),
        "in-band error frame missing: {sse}"
    );

    let req_id = headers["x-wiwi-request-id"].to_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(4), async {
        while !state.journals.is_complete(&req_id) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("journal finishes after in-band error");
    let evt = find_log(&state, |e| e.status == 502).await;
    assert_eq!(evt.error_code, "api_error");
    assert!(evt.error_message.contains("mid stream exploded"), "{evt:?}");
}

#[tokio::test]
async fn anthropic_inband_error_emits_error_frame_and_message_stop_over_200() {
    let (port, _shared) = spawn_mock(MockBehavior::SseAnthropicError).await;
    let state = build_state("anth-err", port, "anthropic", "claude-x", "claude-test", "").await;
    let app = create_app(state.clone());

    let (status, headers, body) = send(
        &app,
        "/v1/messages",
        json!({
            "model": "claude-x", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }),
        MASTER,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let sse = String::from_utf8_lossy(&body);
    assert!(
        sse.contains("event: error") || sse.contains("anthropic overloaded"),
        "{sse}"
    );
    assert!(
        sse.contains("event: message_stop"),
        "Anthropic error stream must be terminated with message_stop: {sse}"
    );
}

#[tokio::test]
async fn force_mapping_false_uses_first_hop_alias_for_response_model() {
    let (port, _shared) = spawn_mock(MockBehavior::JsonOk).await;
    let state = build_state(
        "force-mapping",
        port,
        "openai",
        "real-group",
        "upstream-model-x",
        "  model_group_alias:\n    alias-show:\n      target: real-group\n      force_mapping: false\n    alias-hide:\n      target: real-group\n      force_mapping: true\n    alias-mid: alias-show\n",
    )
    .await;
    // `extra_yaml` is appended inside `router_settings:` — pass correct keys there.
    let app = create_app(state.clone());
    for (alias, expected_model) in [
        ("alias-show", "real-group"),
        ("alias-hide", "alias-hide"),
        // First hop `alias-mid` is a plain string (not a ModelAliasEntry):
        // intermediate hop `alias-show`'s force_mapping must NOT apply.
        ("alias-mid", "alias-mid"),
    ] {
        let (status, _, body) = send(
            &app,
            "/v1/chat/completions",
            json!({"model": alias, "stream": false, "messages": [{"role": "user", "content": "hi"}]}),
            MASTER,
            &[],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{alias}: {}",
            String::from_utf8_lossy(&body)
        );
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["model"], json!(expected_model), "alias {alias}");
    }
}

#[tokio::test]
async fn translation_warning_headers_on_nonstream_and_stream_and_log_response_body() {
    let (port, _shared) = spawn_mock(MockBehavior::JsonOk).await;
    let state = build_state("warn-hdr", port, "openai", "gpt-4o", "gpt-test", "").await;
    let app = create_app(state.clone());
    let anthropic_doc_req = json!({
        "model": "gpt-4o",
        "max_tokens": 32,
        "stream": false,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "QUI="}, "title": "Q3 report", "context": "internal"},
                {"type": "text", "text": "summarize"}
            ]
        }]
    });
    let (status, headers, body) =
        send(&app, "/v1/messages", anthropic_doc_req.clone(), MASTER, &[]).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let w = headers
        .get("x-wiwi-translation-warnings")
        .and_then(|v| v.to_str().ok())
        .expect("non-stream translation warnings header");
    assert!(
        w.contains("title/context"),
        "unexpected warning header: {w}"
    );

    // Streaming path gets the header from pump-recorded warnings and captures
    // streamed response_body + stop_reason into the spend log.
    let mut stream_req = anthropic_doc_req.clone();
    stream_req["stream"] = json!(true);
    let (port2, _shared2) = spawn_mock(MockBehavior::SseText("hello streamed")).await;
    let state2 = build_state(
        "warn-hdr-stream",
        port2,
        "openai",
        "gpt-4o",
        "gpt-test",
        "wiwi_settings:\n  store_prompts_in_spend_logs: true\n",
    )
    .await;
    let app2 = create_app(state2.clone());
    let (sstatus, sheaders, sbody) = send(&app2, "/v1/messages", stream_req, MASTER, &[]).await;
    assert_eq!(sstatus, StatusCode::OK);
    let sw = sheaders
        .get("x-wiwi-translation-warnings")
        .and_then(|v| v.to_str().ok())
        .expect("stream translation warnings header from live pump metadata");
    assert!(
        sw.contains("title/context"),
        "unexpected stream warning: {sw}"
    );
    let sse_text = String::from_utf8_lossy(&sbody);
    assert!(sse_text.contains("hello streamed"), "{sse_text}");
    let req_id = sheaders["x-wiwi-request-id"].to_str().unwrap().to_string();
    let rb = find_response_body_row(&state2, &req_id).await;
    assert_eq!(rb["text"], json!("hello streamed"));
    assert_eq!(rb["streamed"], json!(true));
    assert_eq!(rb["stop_reason"], json!("stop"));
    assert_eq!(rb["usage"]["prompt_tokens"], json!(6));
}

#[tokio::test]
async fn count_tokens_matches_core_estimate_request_tokens_with_tools_and_thinking() {
    let (port, _shared) = spawn_mock(MockBehavior::JsonOk).await;
    let state = build_state("count-tok", port, "openai", "gpt-4o", "gpt-test", "").await;
    let app = create_app(state.clone());

    let body = json!({
        "model": "gpt-4o",
        "max_tokens": 128,
        "messages": [
            {"role": "user", "content": "Find the quarterly numbers in the attached screenshot."},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "I should call the lookup tool with quarter Q3 and check revenue carefully."},
                {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"quarter": "Q3", "region": "EMEA"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "Revenue was 12.5M with 8% growth"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB"}}
            ]}
        ],
        "tools": [{
            "name": "lookup",
            "description": "Look up financial figures for a quarter and region",
            "input_schema": {
                "type": "object",
                "properties": {
                    "quarter": {"type": "string", "enum": ["Q1", "Q2", "Q3", "Q4"]},
                    "region": {"type": "string"}
                },
                "required": ["quarter"]
            }
        }]
    });
    let (status, _, resp_body) =
        send(&app, "/v1/messages/count_tokens", body.clone(), MASTER, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_slice(&resp_body).unwrap();
    let obj = serde_json::from_value::<serde_json::Map<String, Value>>(body).unwrap();
    let ir_req = wiwi_wire::anthropic_messages::decode_request(&obj).unwrap();
    let model = ir_req.model.clone();
    let ctx = RequestContext::new(Surface::Messages, ir_req);
    let expected = wiwi_core::gateway::estimate_request_tokens(&ctx, Some(&model))
        .await
        .max(1);
    assert_eq!(v["input_tokens"], json!(expected));
    assert!(
        expected > 50,
        "tool schema/thinking/media must contribute: {expected}"
    );
}

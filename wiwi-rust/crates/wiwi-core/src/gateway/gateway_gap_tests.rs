use super::*;
use serde_json::json;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiwi_config::models::{
    CacheSettings, GeneralSettings, HealerSettings, ProviderDef, ProviderType, RouterSettings,
    TelemetrySettings, WiwiSettings,
};
use wiwi_ir::{Message, Part, Role, TextPart};

fn router_with(
    pt: ProviderType,
    base_url: &str,
    model_id: &str,
    tweak: impl FnOnce(&mut RouterSettings),
) -> Arc<Router> {
    let mut rs = RouterSettings {
        num_retries: 0,
        ..Default::default()
    };
    tweak(&mut rs);
    let pdef = ProviderDef {
        name: "p0".to_string(),
        provider: pt,
        base_url: Some(base_url.to_string()),
        timeout_s: Some(5.0),
        extra_headers: Default::default(),
        round_robin: true,
        enabled: true,
        keys: vec![wiwi_config::models::KeyDef {
            label: "k0".to_string(),
            key: "sk-test-key".to_string(),
            enabled: true,
            weight: 1,
        }],
        alias_id: None,
    };
    let params: wiwi_config::models::DeploymentParams =
        serde_json::from_value(json!({"provider": "p0", "model": model_id})).unwrap();
    let cfg = wiwi_config::models::WiwiConfig {
        providers: vec![pdef],
        model_list: vec![wiwi_config::models::ModelEntry {
            model_name: "g".to_string(),
            wiwi_params: params,
        }],
        router_settings: rs,
        general_settings: GeneralSettings::default(),
        wiwi_settings: WiwiSettings::default(),
        cache_settings: CacheSettings::default(),
        healer: HealerSettings::default(),
        telemetry: TelemetrySettings::default(),
        realtime: wiwi_config::models::RealtimeSettings::default(),
    };
    Arc::new(Router::new(&cfg).unwrap())
}

fn cost_for(pt: &str, model_id: &str) -> SharedCostEngine {
    let mut engine = CostEngine::new(None);
    engine.register(&format!("{pt}/{model_id}"), 1e-5, 2e-5);
    Arc::new(RwLock::new(engine))
}

fn req_ctx(stream: bool) -> RequestContext {
    let req = ir::Request {
        model: "g".to_string(),
        messages: vec![Message {
            role: Role::User,
            parts: vec![Part::Text(TextPart {
                text: "hello world".to_string(),
                cache_control: None,
            })],
        }],
        stream,
        ..Default::default()
    };
    let mut c = RequestContext::new(Surface::Chat, req);
    c.group = Some("g".to_string());
    c
}

fn http_response(status: u16, extra: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    )
    .into_bytes();
    for (k, v) in extra {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

async fn serve_many(responses: Vec<Vec<u8>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for resp in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = sock.write_all(&resp).await;
            let _ = sock.shutdown().await;
        }
    });
    format!("http://{addr}")
}

#[test]
fn http_pool_limits_defaults_match_python_httpx_limits() {
    let d = HttpPoolLimits::default();
    assert_eq!((d.max_connections, d.max_keepalive_connections), (200, 40));
    assert_eq!(d.keepalive_expiry_s, 30.0);
}

#[tokio::test]
async fn with_http_limits_builds_custom_pool_client() {
    let base = serve_many(vec![http_response(
        200,
        &[("content-type", "application/json")],
        br#"{"id":"c1","object":"chat.completion","created":1,"model":"gpt-test","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}}"#,
    )])
    .await;
    let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
    let gw = Gateway::with_http_limits(
        router,
        cost_for("openai", "gpt-test"),
        true,
        HttpPoolLimits {
            max_connections: 5,
            max_keepalive_connections: 0,
            keepalive_expiry_s: 0.2,
        },
    );
    let mut c = req_ctx(false);
    let turn = gw
        .complete(&mut c)
        .await
        .expect("custom pool serves request");
    assert_eq!(turn.text, "ok");
}

#[tokio::test]
async fn pump_forwards_stream_start_usage_once_on_opening_frame() {
    let sse = [
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"cache_read_input_tokens\":7,\"cache_creation_input_tokens\":4}}}\n",
        "",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n",
        "",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n",
        "",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n",
        "",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n",
        "",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
        "",
        "",
    ]
    .join("\n");
    let base = serve_many(vec![http_response(
        200,
        &[("content-type", "text/event-stream")],
        sse.as_bytes(),
    )])
    .await;
    let router = router_with(ProviderType::Anthropic, &base, "claude-test", |_| {});
    let gw = Gateway::new(router, cost_for("anthropic", "claude-test"), true);
    let mut out = gw.stream(req_ctx(true));
    let mut deltas = Vec::new();
    while let Some(item) = out.rx.recv().await {
        if let StreamItem::Delta(d) = item {
            deltas.push(d);
        }
    }
    let _ = out.handle.await.unwrap();
    let starts: Vec<&dl::StreamStart> = deltas
        .iter()
        .filter_map(|d| match d {
            dl::IRStreamDelta::StreamStart(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts.len(),
        1,
        "only one StreamStart may be emitted: {deltas:?}"
    );
    assert_eq!(
        (starts[0].prompt, starts[0].cached, starts[0].cache_creation),
        (12, 7, 4),
        "opening StreamStart must carry upstream message_start counts"
    );
    assert!(matches!(
        deltas.first(),
        Some(dl::IRStreamDelta::StreamStart(_))
    ));
}

fn chat_chunk(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({
            "id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "gpt-test",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
        })
    )
}

#[tokio::test]
async fn via_stream_success_credits_key_once_without_pump_side_effects() {
    let body = format!(
        "{}data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":4,\"completion_tokens\":1}}}}\n\ndata: [DONE]\n\n",
        chat_chunk("hi")
    );
    let base = serve_many(vec![http_response(
        200,
        &[("content-type", "text/event-stream")],
        body.as_bytes(),
    )])
    .await;
    let router = router_with(ProviderType::Opencode, &base, "qwen3.8-max", |_| {});
    let gw = Gateway::new(router, cost_for("opencode", "qwen3.8-max"), true);
    let mut c = req_ctx(false);
    let turn = gw.complete(&mut c).await.expect("via-stream completes");
    assert_eq!(turn.text, "hi");
    assert_eq!(
        c.attempts.len(),
        1,
        "inline via-stream records one attempt, not pump + retry duplicates: {:?}",
        c.attempts
    );
    assert_eq!(c.attempts[0].status, "ok");
    let (_, deps) = gw.router.resolve_group("g");
    let keys = deps[0].provider.keys();
    let k0 = keys.iter().find(|k| k.label == "k0").unwrap();
    assert_eq!(
        k0.req_count, 1,
        "key must be credited on_result(200) exactly once by execute_with_retries"
    );
}

#[tokio::test]
async fn via_stream_stream_error_maps_502_and_bills_partial_once() {
    // An SSE `error` object decodes to StreamError kind="status", which
    // Python maps to WiwiError(502, "api_error", msg, retryable=False).
    let body = format!(
        "{}data: {{\"error\":{{\"message\":\"quota refused\"}}}}\n\n",
        chat_chunk("hello partial")
    );
    let base = serve_many(vec![http_response(
        200,
        &[("content-type", "text/event-stream")],
        body.as_bytes(),
    )])
    .await;
    let router = router_with(ProviderType::Opencode, &base, "qwen3.8-max", |_| {});
    let gw = Gateway::new(router, cost_for("opencode", "qwen3.8-max"), true);
    let mut c = req_ctx(false);
    let err = gw.complete(&mut c).await.unwrap_err();
    assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
    assert!(!err.retryable, "kind=status must map to retryable=false");
    assert_eq!(err.message, "quota refused");
    assert!(
        c.usage.is_some(),
        "partial delivery must be priced into ctx before failing"
    );
    assert!(c.attempts.iter().all(|a| a.status != "ok"));
}

#[tokio::test]
async fn via_stream_truncated_and_loop_and_idle_map_like_python() {
    // 1. Truncated stream: content then EOF with no Finish/[DONE].
    let trunc_base = serve_many(vec![http_response(
        200,
        &[("content-type", "text/event-stream")],
        chat_chunk("partial text").as_bytes(),
    )])
    .await;
    let r1 = router_with(ProviderType::Opencode, &trunc_base, "qwen3.8-max", |_| {});
    let gw1 = Gateway::new(r1, cost_for("opencode", "qwen3.8-max"), true);
    let mut c1 = req_ctx(false);
    let e1 = gw1.complete(&mut c1).await.unwrap_err();
    assert_eq!(
        (e1.status, e1.etype.as_str(), e1.retryable),
        (502, "api_connection_error", true)
    );
    assert_eq!(e1.message, "upstream stream ended without completion");
    assert!(c1.usage.is_some());

    // 2. Repetition loop -> non-retryable 400 with exact message.
    let mut loop_body = String::new();
    for _ in 0..40 {
        loop_body.push_str(&chat_chunk("repeat "));
    }
    let loop_base = serve_many(vec![http_response(
        200,
        &[("content-type", "text/event-stream")],
        loop_body.as_bytes(),
    )])
    .await;
    let r2 = router_with(ProviderType::Opencode, &loop_base, "qwen3.8-max", |rs| {
        rs.stream_loop_detection = true;
        rs.stream_loop_limit = 10;
    });
    let gw2 = Gateway::new(r2, cost_for("opencode", "qwen3.8-max"), true);
    let mut c2 = req_ctx(false);
    let e2 = gw2.complete(&mut c2).await.unwrap_err();
    assert_eq!(
        (e2.status, e2.etype.as_str(), e2.retryable),
        (400, "api_error", false)
    );
    assert_eq!(e2.message, "model loop detected (10 repeating chunks)");
    assert!(c2.usage.is_some());

    // 3. Pre-content idle timeout -> 504 timeout with retryable=true.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
                .await;
            tokio::time::sleep(Duration::from_millis(1200)).await;
        }
    });
    let r3 = router_with(
        ProviderType::Opencode,
        &format!("http://{addr}"),
        "qwen3.8-max",
        |rs| {
            rs.stream_first_chunk_timeout_s = 0.2;
            rs.stream_idle_timeout_s = 0.3;
        },
    );
    let gw3 = Gateway::new(r3, cost_for("opencode", "qwen3.8-max"), true);
    let mut c3 = req_ctx(false);
    let t0 = Instant::now();
    let e3 = gw3.complete(&mut c3).await.unwrap_err();
    assert!(
        t0.elapsed() < Duration::from_millis(1000),
        "watchdog must fire"
    );
    assert_eq!(
        (e3.status, e3.etype.as_str(), e3.retryable),
        (504, "timeout", true)
    );
    assert_eq!(e3.message, "upstream produced no output within 0.2s");
}

#[tokio::test]
async fn truncated_live_stream_notes_failure_and_records_failed_key() {
    let body = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n";
    let base = serve_many(vec![http_response(
        200,
        &[("content-type", "text/event-stream")],
        body,
    )])
    .await;
    let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
    let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
    let out = gw.stream(req_ctx(true));
    let mut rx = out.rx;
    let mut errors = Vec::new();
    while let Some(item) = rx.recv().await {
        if let StreamItem::Delta(dl::IRStreamDelta::StreamError(e)) = item {
            errors.push(e);
        }
    }
    let ctx = out.handle.await.unwrap();
    assert_eq!(errors.len(), 1, "exactly one terminal StreamError");
    assert_eq!(
        (errors[0].message.as_str(), errors[0].kind.as_str()),
        ("upstream stream ended without completion", "connection")
    );
    assert!(ctx.usage.is_some(), "partial usage priced before failure");
    assert!(
        ctx.stream_failed_labels_for("p0").contains("k0"),
        "truncated stream must record failed key so resume cannot pick it"
    );
}

#[tokio::test]
async fn pump_deltas_count_chars_forward_start_and_detect_loop() {
    let base = "http://127.0.0.1:9";
    let router = router_with(ProviderType::Openai, base, "gpt-test", |_| {});
    let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
    let mut c = req_ctx(true);
    let (tx, mut rx) = mpsc::channel(16);
    let mut text_len = 0usize;
    let mut usage = None;
    let mut finish = None;
    let mut saw_terminal = false;
    let mut saw_content = false;
    let mut detector = LoopDetector::new(10);
    let schemas = tool_schemas(&c);
    let mut open = HashMap::new();
    let mut args = HashMap::new();
    let deltas = vec![
        dl::IRStreamDelta::StreamStart(dl::StreamStart {
            prompt: 9,
            ..Default::default()
        }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "é🙂".to_string(),
        }),
    ];
    let f = gw
        .apply_pump_deltas(
            deltas,
            &mut c,
            &tx,
            false,
            &mut text_len,
            &mut usage,
            &mut finish,
            &mut saw_terminal,
            &mut saw_content,
            &mut detector,
            10,
            &schemas,
            &mut open,
            &mut args,
        )
        .await;
    assert!(f.is_none());
    assert_eq!(
        text_len, 2,
        "text_len must count chars like Python len(), not UTF-8 bytes"
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(dl::IRStreamDelta::StreamStart(_))
    ));
    assert!(saw_content);
    assert_eq!(c.stream_start_usage.as_ref().map(|u| u.prompt), Some(9));

    // Same delta path aborts on a repetition loop with note=false kind="unknown".
    let loop_deltas: Vec<_> = (0..30)
        .map(|_| {
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "loop".to_string(),
            })
        })
        .collect();
    let f2 = gw
        .apply_pump_deltas(
            loop_deltas,
            &mut c,
            &tx,
            false,
            &mut text_len,
            &mut usage,
            &mut finish,
            &mut saw_terminal,
            &mut saw_content,
            &mut detector,
            10,
            &schemas,
            &mut open,
            &mut args,
        )
        .await
        .expect("loop must trip");
    assert_eq!((f2.1.as_str(), f2.4, f2.5), ("unknown", false, true));
    assert!(f2.0.starts_with("model loop detected"));
}

#[tokio::test]
async fn preconnect_stream_failure_is_out_of_band_with_retry_after() {
    let body = br#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#;
    let base = serve_many(vec![http_response(
        429,
        &[("content-type", "application/json"), ("retry-after", "7")],
        body,
    )])
    .await;
    let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
    let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
    let mut out = gw.stream(req_ctx(true));
    let mut items = Vec::new();
    while let Some(i) = out.rx.recv().await {
        items.push(i);
    }
    assert!(
        !items
            .iter()
            .any(|i| matches!(i, StreamItem::Delta(dl::IRStreamDelta::StreamError(_)))),
        "pre-connect failure must not be delivered as an in-band StreamError item"
    );
    let ctx = out.handle.await.unwrap();
    assert_eq!(ctx.status, 429);
    let err = ctx
        .error
        .as_deref()
        .and_then(|e| e.downcast_ref::<WiwiError>())
        .expect("ctx.error carries the WiwiError");
    assert_eq!((err.status, err.etype.as_str()), (429, "rate_limit_error"));
    assert_eq!(err.retry_after, Some(7.0));
    assert!(
        !ctx.attempts.is_empty(),
        "failed attempt still recorded on ctx"
    );
}

#[test]
fn prior_attempt_count_includes_unmerged_pending_snapshots() {
    let mut c = req_ctx(true);
    for _ in 0..2 {
        c.note_attempt("g/m", "p0", "k0", "http_500", 1, "", "m");
    }
    let mut snap = req_ctx(true);
    for _ in 0..3 {
        snap.note_attempt("g/m", "p0", "k0", "http_429", 1, "", "m");
    }
    let pending = StdMutex::new(vec![snap]);
    assert_eq!(prior_attempt_count(&c, &pending), 5);
}
#[test]
fn delta_has_content_excludes_empty_and_signature_only_deltas() {
    // Round 234 parity: an empty TextDelta, or a signature-only
    // ThinkingDelta (no text/data/encrypted_content), must not count
    // as content -- it must not cut the generous pre-content idle
    // budget down to the tight between-content budget before any
    // real token has arrived.
    assert!(!delta_has_content(&dl::IRStreamDelta::TextDelta(
        dl::TextDelta {
            text: String::new(),
        }
    )));
    assert!(delta_has_content(&dl::IRStreamDelta::TextDelta(
        dl::TextDelta {
            text: "x".to_string(),
        }
    )));
    assert!(!delta_has_content(&dl::IRStreamDelta::ThinkingDelta(
        dl::ThinkingDelta {
            text: String::new(),
            signature: Some("sig-1".to_string()),
            block_type: None,
            data: None,
            ..Default::default()
        },
    )));
    assert!(delta_has_content(&dl::IRStreamDelta::ThinkingDelta(
        dl::ThinkingDelta {
            text: "thinking...".to_string(),
            ..Default::default()
        },
    )));
}

#[tokio::test]
async fn stream_text_decodes_as_utf8_regardless_of_charset_header() {
    // Round 234 parity: upstream SSE bytes are always decoded as UTF-8
    // (`String::from_utf8_lossy`), never via a charset the Content-Type
    // header names. A `charset=utf-16` (or any non-UTF-8 charset) header
    // on an actually-UTF-8 body must not crash or mojibake the text --
    // Python had to stop trusting `resp.encoding` for this; the Rust
    // port never reads that header for decoding at all.
    let text = "héllo 世界";
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
    );
    let base = serve_many(vec![http_response(
        200,
        &[("content-type", "text/event-stream; charset=utf-16")],
        body.as_bytes(),
    )])
    .await;
    let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
    let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
    let out = gw.stream(req_ctx(true));
    let mut rx = out.rx;
    let mut collected = String::new();
    while let Some(item) = rx.recv().await {
        if let StreamItem::Delta(dl::IRStreamDelta::TextDelta(t)) = item {
            collected.push_str(&t.text);
        }
    }
    let _ctx = out.handle.await.unwrap();
    assert_eq!(collected, text);
}

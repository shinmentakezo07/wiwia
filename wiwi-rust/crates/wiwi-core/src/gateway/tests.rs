use super::*;
use serde_json::json;
use wiwi_config::models::{
    CacheSettings, GeneralSettings, HealerSettings, RealtimeSettings, TelemetrySettings,
    WiwiSettings,
};
use wiwi_ir::{Message, Part, Role, TextPart};

fn key_def(label: &str) -> wiwi_config::models::KeyDef {
    wiwi_config::models::KeyDef {
        label: label.to_string(),
        key: format!("sk-{label}"),
        weight: 1,
        enabled: true,
    }
}

fn router_for(base_url: &str, deployments: usize) -> Arc<Router> {
    let mut providers: Vec<wiwi_config::models::ProviderDef> = Vec::new();
    let mut model_list = Vec::new();
    for i in 0..deployments {
        let name = format!("p{i}");
        providers.push(wiwi_config::models::ProviderDef {
            name: name.clone(),
            provider: wiwi_config::models::ProviderType::Openai,
            base_url: Some(base_url.to_string()),
            timeout_s: Some(5.0),
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys: vec![key_def(&format!("k{i}"))],
            alias_id: None,
        });
        let params: wiwi_config::models::DeploymentParams = serde_json::from_value(json!({
            "provider": name,
            "model": "gpt-test",
        }))
        .unwrap();
        model_list.push(wiwi_config::models::ModelEntry {
            model_name: "g".to_string(),
            wiwi_params: params,
        });
    }
    let cfg = wiwi_config::models::WiwiConfig {
        providers,
        model_list,
        router_settings: wiwi_config::models::RouterSettings::default(),
        general_settings: GeneralSettings::default(),
        wiwi_settings: WiwiSettings::default(),
        cache_settings: CacheSettings::default(),
        healer: HealerSettings::default(),
        telemetry: TelemetrySettings::default(),
        realtime: RealtimeSettings::default(),
    };
    Arc::new(Router::new(&cfg).unwrap())
}

fn cost_engine() -> SharedCostEngine {
    let mut engine = CostEngine::new(None);
    engine.register("openai/gpt-test", 1e-6, 2e-6);
    Arc::new(RwLock::new(engine))
}

fn gateway_for(base_url: &str, deployments: usize) -> Arc<Gateway> {
    Gateway::new(router_for(base_url, deployments), cost_engine(), true)
}

fn ctx(stream: bool) -> RequestContext {
    let req = ir::Request {
        model: "g".to_string(),
        messages: vec![Message {
            role: Role::User,
            parts: vec![Part::Text(TextPart {
                text: "hello".into(),
                cache_control: None,
            })],
        }],
        stream,
        tools: vec![ir::Tool {
            name: "lookup".into(),
            description: "find".into(),
            parameters_json_schema: json!({"type": "object"}).as_object().unwrap().clone(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut ctx = RequestContext::new(Surface::Chat, req);
    ctx.group = Some("g".to_string());
    ctx
}

async fn serve_once(status: u16, extra: Vec<(&'static str, String)>, body: Vec<u8>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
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
        let mut resp = format!("HTTP/1.1 {status} X\r\n").into_bytes();
        for (k, v) in extra {
            resp.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        resp.extend_from_slice(
            format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        );
        resp.extend_from_slice(&body);
        let _ = sock.write_all(&resp).await;
        let _ = sock.flush().await;
    });
    format!("http://{addr}")
}

fn completion_body() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "id": "c1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hello there"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    }))
    .unwrap()
}

fn sse_body() -> Vec<u8> {
    [
        r#"data: {"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#,
        "",
        r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
        "",
        "data: [DONE]",
        "",
        "",
    ]
    .join("\n")
    .into_bytes()
}

#[test]
fn flatten_text_includes_tool_schemas_and_media_is_separate() {
    let base_ctx = ctx(false);
    let text = flatten_request_text(&base_ctx);
    assert!(text.contains("hello"));
    assert!(text.contains("lookup"));
    assert!(text.contains("parameters") || text.contains("object"));
    assert_eq!(media_tokens(&base_ctx), 0);
    let mut with_image = ctx(false);
    with_image.ir_req.messages[0]
        .parts
        .push(Part::Image(ir::ImagePart {
            b64: Some("A".repeat(400)),
            mime: "image/png".into(),
            ..Default::default()
        }));
    assert!(media_tokens(&with_image) > 0);
}

#[test]
fn speaks_messages_follows_the_wire_not_the_provider_name() {
    let router = router_for("https://x/v1", 1);
    let (_, deps) = router.resolve_group("g");
    let dep = deps[0].clone();
    assert!(!speaks_messages(&dep));
    assert!(prompt_includes_cached(&dep));
}

#[test]
fn merge_sums_usage_and_dedupes_warnings() {
    let mut origin = ctx(false);
    origin.usage = Some(ir::Usage {
        prompt_tokens: 5,
        completion_tokens: 2,
        ..Default::default()
    });
    origin.cost = 0.01;
    origin
        .metadata
        .insert("translation_warnings".into(), json!(["a"]));
    let mut resumed = ctx(false);
    resumed.usage = Some(ir::Usage {
        prompt_tokens: 7,
        completion_tokens: 3,
        cached_tokens: 2,
        estimated: true,
        ..Default::default()
    });
    resumed.cost = 0.02;
    resumed.cache_hit = true;
    resumed
        .metadata
        .insert("translation_warnings".into(), json!(["a", "b"]));
    merged_stream_usage(&mut resumed, 0.5);
    merge_resume_context(&mut origin, Some(&resumed));
    let u = origin.usage.unwrap();
    assert_eq!(
        (u.prompt_tokens, u.completion_tokens, u.cached_tokens),
        (12, 5, 2)
    );
    assert!(u.estimated);
    assert!((origin.cost - 0.03).abs() < 1e-12);
    assert!(origin.cache_hit);
    let warnings = origin.metadata["translation_warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    let su = origin.stream_usage.unwrap();
    assert_eq!((su.prompt, su.output), (7, 3));
    assert!((su.cost - 0.5).abs() < 1e-12);
}

fn merged_stream_usage(ctx: &mut RequestContext, cost: f64) {
    ctx.stream_usage = Some(dl::UsageFinal {
        prompt: 7,
        output: 3,
        cost,
        ..Default::default()
    });
}

#[test]
fn accumulated_usage_sums_the_attempt_frames() {
    let mut origin = ctx(false);
    origin.usage = Some(ir::Usage {
        prompt_tokens: 4,
        completion_tokens: 1,
        ..Default::default()
    });
    origin.cost = 0.1;
    let mut resumed = ctx(false);
    resumed.usage = Some(ir::Usage {
        prompt_tokens: 6,
        completion_tokens: 2,
        ..Default::default()
    });
    resumed.cost = 0.2;
    let total = accumulated_stream_usage(&origin, &[resumed]).unwrap();
    assert_eq!((total.prompt, total.output), (10, 3));
    assert!((total.cost - 0.3).abs() < 1e-12);
    assert!(accumulated_stream_usage(&ctx(false), &[]).is_none());
}

fn router_with_keys(labels: &[&str]) -> Arc<Router> {
    let cfg = wiwi_config::models::WiwiConfig {
        providers: vec![wiwi_config::models::ProviderDef {
            name: "p0".into(),
            provider: wiwi_config::models::ProviderType::Openai,
            base_url: Some("http://127.0.0.1:9/v1".into()),
            timeout_s: Some(5.0),
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys: labels.iter().map(|l| key_def(l)).collect(),
            alias_id: None,
        }],
        model_list: vec![wiwi_config::models::ModelEntry {
            model_name: "g".into(),
            wiwi_params: serde_json::from_value(json!({
                "provider": "p0",
                "model": "gpt-test",
            }))
            .unwrap(),
        }],
        router_settings: wiwi_config::models::RouterSettings::default(),
        general_settings: GeneralSettings::default(),
        wiwi_settings: WiwiSettings::default(),
        cache_settings: CacheSettings::default(),
        healer: HealerSettings::default(),
        telemetry: TelemetrySettings::default(),
        realtime: RealtimeSettings::default(),
    };
    Arc::new(Router::new(&cfg).unwrap())
}

#[test]
fn resume_needs_a_deployment_with_a_clean_key() {
    let gw = Gateway::new(router_with_keys(&["k0", "k1"]), cost_engine(), true);
    let ctx = ctx(true);
    assert_eq!(gw.resume_candidates(&ctx).len(), 1);
    // A pre-connect failure or a dropped stream records its credential;
    // the deployment is still a candidate on its sibling key.
    ctx.record_stream_failure("p0", "k0");
    let candidates = gw.resume_candidates(&ctx);
    assert_eq!(candidates.len(), 1);
    let (key, _) = candidates[0]
        .provider
        .pick_key(&ctx.stream_failed_labels_for("p0"), 1.0);
    assert_eq!(key.unwrap().label, "k1");
    // Every key burnt: the deployment must not be resumed on a repeat.
    ctx.record_stream_failure("p0", "k1");
    assert!(gw.resume_candidates(&ctx).is_empty());
}

#[test]
fn log_event_reports_rate_and_attempts() {
    let mut ctx = ctx(true);
    ctx.usage = Some(ir::Usage {
        prompt_tokens: 10,
        completion_tokens: 100,
        ..Default::default()
    });
    ctx.cost = 0.5;
    ctx.status = 200;
    ctx.note_attempt("g/gpt-test", "p", "k", "ok", 120, "", "gpt-test");
    let started = ctx.started;
    ctx.first_token_at = Some(started + Duration::from_millis(200));
    ctx.last_token_at = Some(started + Duration::from_millis(2200));
    let ev = build_log_event(&ctx);
    assert_eq!(ev.tok_out, 100);
    assert_eq!(ev.attempts.len(), 1);
    assert_eq!(ev.attempts[0]["key"], json!("k"));
    assert!((ev.ttft_ms - 200.0).abs() < 1.0);
    assert!((ev.tps - 50.0).abs() < 0.5, "{}", ev.tps);
    assert!(ev.was_stream);
    assert_eq!(ev.model_group, "g");
}

#[tokio::test]
async fn complete_decodes_prices_and_logs_the_attempt() {
    let base = serve_once(
        200,
        vec![("content-type", "application/json".into())],
        completion_body(),
    )
    .await;
    let gw = gateway_for(&base, 1);
    let mut ctx = ctx(false);
    let turn = gw.complete(&mut ctx).await.unwrap();
    assert_eq!(turn.text, "hello there");
    assert_eq!(turn.usage.prompt_tokens, 10);
    let usage = ctx.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (10, 5));
    // 10 fresh input @ $1e-6 + 5 output @ $2e-6.
    assert!((ctx.cost - (10e-6 + 10e-6)).abs() < 1e-12, "{}", ctx.cost);
    assert_eq!(ctx.attempts.len(), 1);
    assert_eq!(ctx.attempts[0].status, "ok");
}

#[tokio::test]
async fn upstream_429_is_classified_and_cools_the_key() {
    let base = serve_once(
        429,
        vec![("retry-after", "7".into())],
        br#"{"error":{"message":"slow down"}}"#.to_vec(),
    )
    .await;
    let gw = gateway_for(&base, 1);
    let mut ctx = ctx(false);
    let err = gw.complete(&mut ctx).await.unwrap_err();
    assert_eq!((err.status, err.etype.as_str()), (429, "rate_limit_error"));
    assert_eq!(err.retry_after, Some(7.0));
    let acct = gw.router.provider("p0").unwrap();
    assert_eq!(acct.get_key("k0").unwrap().status, "cooling");
}

#[tokio::test]
async fn a_failing_first_deployment_fails_over_to_the_second() {
    // One server answers 500, a second answers 200. The router picks
    // providers by cross-provider WRR, so both are candidates.
    let bad = serve_once(500, vec![], br#"{"error":{"message":"boom"}}"#.to_vec()).await;
    let good = serve_once(
        200,
        vec![("content-type", "application/json".into())],
        completion_body(),
    )
    .await;
    let mut providers = Vec::new();
    let mut model_list = Vec::new();
    for (i, base) in [bad.as_str(), good.as_str()].iter().enumerate() {
        providers.push(wiwi_config::models::ProviderDef {
            name: format!("p{i}"),
            provider: wiwi_config::models::ProviderType::Openai,
            base_url: Some((*base).to_string()),
            timeout_s: Some(5.0),
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys: vec![key_def(&format!("k{i}"))],
            alias_id: None,
        });
        let params: wiwi_config::models::DeploymentParams =
            serde_json::from_value(json!({"provider": format!("p{i}"), "model": "gpt-test"}))
                .unwrap();
        model_list.push(wiwi_config::models::ModelEntry {
            model_name: "g".to_string(),
            wiwi_params: params,
        });
    }
    let cfg = wiwi_config::models::WiwiConfig {
        providers,
        model_list,
        router_settings: wiwi_config::models::RouterSettings::default(),
        general_settings: GeneralSettings::default(),
        wiwi_settings: WiwiSettings::default(),
        cache_settings: CacheSettings::default(),
        healer: HealerSettings::default(),
        telemetry: TelemetrySettings::default(),
        realtime: RealtimeSettings::default(),
    };
    let router = Arc::new(Router::new(&cfg).unwrap());
    let gw = Gateway::new(router, cost_engine(), true);
    let mut ctx = ctx(false);
    let turn = gw.complete(&mut ctx).await.unwrap();
    assert_eq!(turn.text, "hello there");
    assert_eq!(ctx.attempts.len(), 2, "{:?}", ctx.attempts);
    assert!(ctx.attempts.iter().any(|a| a.status == "http_500"));
}

#[tokio::test]
async fn streaming_emits_one_start_text_usage_finish_and_end() {
    let base = serve_once(
        200,
        vec![("content-type", "text/event-stream".into())],
        sse_body(),
    )
    .await;
    let gw = gateway_for(&base, 1);
    let mut ctx = ctx(true);
    ctx.ir_req.stream_options_include_usage = true;
    let mut out = gw.stream(ctx);
    let mut deltas: Vec<dl::IRStreamDelta> = Vec::new();
    while let Some(item) = out.rx.recv().await {
        if let StreamItem::Delta(d) = item {
            deltas.push(d);
        }
    }
    let ctx = out.handle.await.unwrap();
    let starts = deltas
        .iter()
        .filter(|d| matches!(d, dl::IRStreamDelta::StreamStart(_)))
        .count();
    assert_eq!(starts, 1, "{deltas:?}");
    let text: String = deltas
        .iter()
        .filter_map(|d| match d {
            dl::IRStreamDelta::TextDelta(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "hi");
    assert!(deltas
        .iter()
        .any(|d| matches!(d, dl::IRStreamDelta::UsageFinal(_))));
    assert!(deltas
        .iter()
        .any(|d| matches!(d, dl::IRStreamDelta::Finish(_))));
    assert!(matches!(deltas.last(), Some(dl::IRStreamDelta::StreamEnd)));
    let usage = ctx.usage.expect("priced");
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (3, 2));
    assert!(ctx.cost > 0.0);
    assert!(ctx.first_token_at.is_some());
    assert_eq!(ctx.attempts.len(), 1);
}

/// Round 242 — the live keep-alive covers every surface, not just
/// Messages. The ping frame used to be gated on `Surface::Messages`, so a
/// silent OpenAI-surface upstream left the client with no bytes at all and
/// an idle proxy could reap the connection. The other surfaces now get the
/// same SSE comment the replay tail already sends.
#[tokio::test]
async fn keep_alive_comment_fires_on_non_anthropic_surfaces() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 2048];
        let _ = sock.read(&mut buf).await;
        sock.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
        sock.flush().await.unwrap();
        // Hold the body back for several ping intervals.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let body = sse_body();
        sock.write_all(format!("{:x}\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        sock.write_all(&body).await.unwrap();
        sock.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        sock.flush().await.unwrap();
    });
    let base = format!("http://{addr}");

    let providers = vec![wiwi_config::models::ProviderDef {
        name: "p0".to_string(),
        provider: wiwi_config::models::ProviderType::Openai,
        base_url: Some(base),
        timeout_s: Some(5.0),
        extra_headers: Default::default(),
        round_robin: true,
        enabled: true,
        keys: vec![key_def("k0")],
        alias_id: None,
    }];
    let params: wiwi_config::models::DeploymentParams =
        serde_json::from_value(json!({"provider": "p0", "model": "gpt-test"})).unwrap();
    let model_list = vec![wiwi_config::models::ModelEntry {
        model_name: "g".to_string(),
        wiwi_params: params,
    }];
    let rs = wiwi_config::models::RouterSettings {
        stream_ping_interval_s: 0.1,
        ..Default::default()
    };
    let cfg = wiwi_config::models::WiwiConfig {
        providers,
        model_list,
        router_settings: rs,
        general_settings: GeneralSettings::default(),
        wiwi_settings: WiwiSettings::default(),
        cache_settings: CacheSettings::default(),
        healer: HealerSettings::default(),
        telemetry: TelemetrySettings::default(),
        realtime: RealtimeSettings::default(),
    };
    let router = Arc::new(Router::new(&cfg).unwrap());
    let gw = Gateway::new(router, cost_engine(), true);
    let mut out = gw.stream(ctx(true));
    let mut frames: Vec<Vec<u8>> = Vec::new();
    while let Some(item) = out.rx.recv().await {
        if let StreamItem::Frame(f) = item {
            frames.push(f);
        }
    }
    let _ = out.handle.await.unwrap();
    assert!(
        frames.iter().any(|f| f == b": keep-alive\n\n"),
        "the keep-alive comment did not fire on the chat surface: {frames:?}"
    );
}

#[tokio::test]
async fn streaming_surfaces_an_upstream_error_envelope() {
    let body = [
        r#"data: {"error":{"message":"model exploded","type":"api_error"}}"#,
        "",
        "",
    ]
    .join("\n")
    .into_bytes();
    let base = serve_once(
        200,
        vec![("content-type", "text/event-stream".into())],
        body,
    )
    .await;
    let gw = gateway_for(&base, 1);
    let out = gw.stream(ctx(true));
    let mut rx = out.rx;
    let mut saw_error = false;
    while let Some(item) = rx.recv().await {
        if let StreamItem::Delta(dl::IRStreamDelta::StreamError(e)) = item {
            assert_eq!(e.message, "model exploded");
            saw_error = true;
        }
    }
    assert!(saw_error);
    let _ = out.handle.await;
}

#[test]
fn empty_deltas_are_not_model_output_for_idle_budget() {
    assert!(!delta_has_content(&dl::IRStreamDelta::TextDelta(
        dl::TextDelta {
            text: String::new()
        }
    )));
    assert!(!delta_has_content(&dl::IRStreamDelta::ThinkingDelta(
        dl::ThinkingDelta {
            text: String::new(),
            signature: Some("sig".into()),
            block_type: None,
            data: None,
            encrypted_content: None,
        }
    )));
    assert!(delta_has_content(&dl::IRStreamDelta::TextDelta(
        dl::TextDelta { text: "x".into() }
    )));
}

fn flatten_single(part: Part) -> String {
    let mut c = ctx(false);
    c.ir_req.tools.clear();
    c.ir_req.messages[0].parts = vec![part];
    flatten_request_text(&c)
}

#[test]
fn flatten_text_treats_empty_strings_as_falsy() {
    assert_eq!(
        flatten_single(Part::Image(ir::ImagePart {
            url: Some(String::new()),
            file_id: Some("fid".into()),
            mime: "image/png".into(),
            ..Default::default()
        })),
        "fid"
    );
    assert_eq!(
        flatten_single(Part::Image(ir::ImagePart {
            url: Some("https://img".into()),
            file_id: Some("fid".into()),
            mime: "image/png".into(),
            ..Default::default()
        })),
        "https://img"
    );
    assert_eq!(
        flatten_single(Part::ToolUse(ir::ToolUsePart {
            id: "t1".into(),
            name: "lookup".into(),
            args: json!({"a": 1}).as_object().unwrap().clone(),
            raw_args: Some(String::new()),
            ..Default::default()
        })),
        "lookup {\"a\":1}"
    );
    assert_eq!(
        flatten_single(Part::ToolUse(ir::ToolUsePart {
            id: "t1".into(),
            name: "lookup".into(),
            args: json!({"a": 1}).as_object().unwrap().clone(),
            raw_args: Some("{\"raw\":true}".into()),
            ..Default::default()
        })),
        "lookup {\"raw\":true}"
    );
    assert_eq!(
        flatten_single(Part::Document(ir::DocumentPart {
            url: Some(String::new()),
            name: Some("report.pdf".into()),
            context: Some("note".into()),
            mime: "application/pdf".into(),
            ..Default::default()
        })),
        "report.pdf note"
    );
    assert_eq!(
        flatten_single(Part::ToolResult(ir::ToolResultPart {
            content: "out".into(),
            images: vec![ir::ImagePart {
                url: Some(String::new()),
                file_id: Some("tr-file".into()),
                mime: "image/png".into(),
                ..Default::default()
            }],
            ..Default::default()
        })),
        "out tr-file"
    );
}

#[test]
fn media_tokens_applies_base64_3_4_once() {
    // Python: raw = (1040 * 3) // 4 = 780; 780 // 260 = 3 png tokens.
    let mut c = ctx(false);
    c.ir_req.messages[0].parts.push(Part::Image(ir::ImagePart {
        b64: Some("A".repeat(1040)),
        mime: "image/png".into(),
        ..Default::default()
    }));
    assert_eq!(media_tokens(&c), 3);
    assert_eq!(media_tokens(&c), estimate_media_tokens(1040, "image/png"));

    // PDF: raw = 21000 bytes -> 6 pages * 1500 = 9000 tokens.
    let mut doc = ctx(false);
    doc.ir_req.messages[0]
        .parts
        .push(Part::Document(ir::DocumentPart {
            b64: Some("B".repeat(28_000)),
            mime: "application/pdf".into(),
            ..Default::default()
        }));
    assert_eq!(media_tokens(&doc), 9000);

    // Empty b64 is falsy in Python and costs nothing.
    let mut empty = ctx(false);
    empty.ir_req.messages[0]
        .parts
        .push(Part::Image(ir::ImagePart {
            b64: Some(String::new()),
            mime: "image/png".into(),
            ..Default::default()
        }));
    assert_eq!(media_tokens(&empty), 0);
}

#[test]
fn via_stream_leftover_tool_calls_flush_sorted_repaired_and_validated() {
    let gw = gateway_for("http://127.0.0.1:9", 1);
    let mut c = ctx(false);
    c.ir_req.tools[0].parameters_json_schema = json!({
        "type": "object",
        "required": ["q"],
        "properties": {"q": {"type": "string"}}
    })
    .as_object()
    .unwrap()
    .clone();
    let schemas = tool_schemas(&c);
    let mut acc = ViaStreamTurnBuilder::default();
    for (idx, id) in [(5, "call-five"), (2, "call-two"), (8, "call-eight")] {
        acc.apply(
            &gw,
            &mut c,
            &schemas,
            dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                index: idx,
                id: id.to_string(),
                name: "lookup".to_string(),
                builtin: None,
                block_type: Default::default(),
            }),
        )
        .unwrap();
    }
    for (idx, frag) in [
        (5, "{\"q\":\"hel"),
        (5, "lo\"}"),
        (2, "{\"q\":42}"),
        (8, "123"),
    ] {
        acc.apply(
            &gw,
            &mut c,
            &schemas,
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: idx,
                args_fragment: frag.to_string(),
            }),
        )
        .unwrap();
    }
    acc.flush_open_calls(&gw, &mut c, &schemas);
    let ids: Vec<&str> = acc.tool_calls.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, vec!["call-two", "call-five", "call-eight"]);
    assert_eq!(acc.tool_calls[1].args.get("q"), Some(&json!("hello")));
    // Unrepairable/non-object raw JSON is preserved verbatim in raw_args.
    assert_eq!(acc.tool_calls[2].raw_args.as_deref(), Some("123"));
    let violations = c.metadata["tool_args_violations"]
        .as_array()
        .expect("validation ran on unclosed calls");
    assert!(!violations.is_empty(), "{violations:?}");
}

#[test]
fn via_stream_stream_error_maps_like_python() {
    let gw = gateway_for("http://127.0.0.1:9", 1);
    for (kind, retryable) in [("status", false), ("timeout", true), ("connection", true)] {
        let mut c = ctx(false);
        let mut acc = ViaStreamTurnBuilder::default();
        let schemas = tool_schemas(&c);
        let err = acc
            .apply(
                &gw,
                &mut c,
                &schemas,
                dl::IRStreamDelta::StreamError(dl::StreamError {
                    message: "boom".into(),
                    kind: kind.to_string(),
                    status: Some(429),
                    etype: Some("rate_limit_error".into()),
                }),
            )
            .unwrap_err();
        assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
        assert_eq!(err.retryable, retryable);
        assert_eq!(err.message, "boom");
    }
}

#[tokio::test]
async fn via_stream_drain_handles_over_4096_bounded_deltas_without_deadlock() {
    let gw = gateway_for("http://127.0.0.1:9", 1);
    let (tx, mut q_rx) = mpsc::channel::<dl::IRStreamDelta>(4096);
    let producer = tokio::spawn(async move {
        for _ in 0..10_000 {
            tx.send(dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "x".to_string(),
            }))
            .await
            .unwrap();
        }
        tx.send(dl::IRStreamDelta::StreamEnd).await.unwrap();
    });
    let mut c = ctx(false);
    let schemas = tool_schemas(&c);
    let mut acc = ViaStreamTurnBuilder::default();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_end = false;
        while let Some(d) = q_rx.recv().await {
            if acc.apply(&gw, &mut c, &schemas, d).unwrap() {
                saw_end = true;
                break;
            }
        }
        assert!(saw_end);
    })
    .await
    .expect("consumer drains concurrently with producer instead of deadlocking");
    producer.await.unwrap();
    assert_eq!(acc.text_parts.len(), 10_000);
}

fn key_ref(label: &str) -> ProviderKeyRef {
    ProviderKeyRef::new(label.to_string(), format!("sk-{label}"))
}

#[tokio::test]
async fn undecodable_200_records_decode_error_without_pricing() {
    for (raw, exc) in [
        (
            "<html>interstitial</html>".as_bytes().to_vec(),
            "JSONDecodeError",
        ),
        ("[1, 2]".as_bytes().to_vec(), "AttributeError"),
    ] {
        let base = serve_once(200, vec![], raw).await;
        let gw = gateway_for(&base, 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        let mut c = ctx(false);
        let err = gw
            .call_once(dep.clone(), key_ref("k0"), &mut c)
            .await
            .unwrap_err();
        assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
        assert!(err.retryable);
        assert_eq!(
            err.message,
            format!(
                "upstream {} returned an undecodable 200 response: {exc}",
                dep.provider.name
            )
        );
        assert_eq!(c.attempts.len(), 1);
        assert_eq!(c.attempts[0].status, "decode_error");
        assert!(c.usage.is_none(), "decode failure must not price the turn");
        assert_eq!(c.cost, 0.0);
    }
}

#[tokio::test]
async fn truncated_200_body_records_transport_read_error_not_decode_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = sock.read(&mut buf).await;
        let resp =
            b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n{\"choices\":";
        sock.write_all(resp).await.unwrap();
        let _ = sock.shutdown().await;
    });
    let gw = gateway_for(&format!("http://{addr}"), 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();
    let mut c = ctx(false);
    let err = gw.call_once(dep, key_ref("k0"), &mut c).await.unwrap_err();
    assert_eq!(
        (err.status, err.etype.as_str()),
        (502, "api_connection_error")
    );
    assert!(err.retryable);
    assert_eq!(c.attempts.len(), 1);
    assert_eq!(c.attempts[0].status, "ReadError");
    assert!(c.usage.is_none());
}

fn force_stream_gateway_for(base_url: &str) -> Arc<Gateway> {
    // The >4096-delta test deliberately repeats "x" thousands of times.
    let router_settings = wiwi_config::models::RouterSettings {
        stream_loop_detection: false,
        ..Default::default()
    };
    let cfg = wiwi_config::models::WiwiConfig {
        providers: vec![wiwi_config::models::ProviderDef {
            name: "opencode_p".into(),
            provider: wiwi_config::models::ProviderType::Opencode,
            base_url: Some(base_url.to_string()),
            timeout_s: Some(5.0),
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys: vec![key_def("k0")],
            alias_id: None,
        }],
        model_list: vec![wiwi_config::models::ModelEntry {
            model_name: "g".into(),
            wiwi_params: serde_json::from_value(json!({
                "provider": "opencode_p",
                "model": "qwen3.8-max",
            }))
            .unwrap(),
        }],
        router_settings,
        general_settings: GeneralSettings::default(),
        wiwi_settings: WiwiSettings::default(),
        cache_settings: CacheSettings::default(),
        healer: HealerSettings::default(),
        telemetry: TelemetrySettings::default(),
        realtime: RealtimeSettings::default(),
    };
    let mut engine = CostEngine::new(None);
    engine.register("opencode/qwen3.8-max", 1e-6, 2e-6);
    Gateway::new(
        Arc::new(Router::new(&cfg).unwrap()),
        Arc::new(RwLock::new(engine)),
        true,
    )
}

async fn serve_sse_batches(batches: Vec<Vec<u8>>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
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
        let head =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        if sock.write_all(head).await.is_err() {
            return;
        }
        for b in batches {
            if sock.write_all(&b).await.is_err() {
                return;
            }
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let _ = sock.shutdown().await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn force_stream_via_stream_drains_over_4096_deltas_end_to_end() {
    // 6000 text deltas in batches, so the consumer must keep draining
    // while the pump runs (old code awaited the pump before reading q_rx
    // and deadlocked once the 4096-slot channel filled).
    let mut batches = Vec::new();
    for _ in 0..60 {
        let mut batch = String::new();
        for _ in 0..100 {
            batch.push_str(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\n",
            );
        }
        batches.push(batch.into_bytes());
    }
    batches.push(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":6000}}\n\ndata: [DONE]\n\n".to_vec());
    let base = serve_sse_batches(batches).await;
    let gw = force_stream_gateway_for(&base);
    let (_, deps) = gw.router.resolve_group("g");
    let mut c = ctx(false);
    let turn = tokio::time::timeout(
        Duration::from_secs(10),
        gw.call_once(deps[0].clone(), key_ref("k0"), &mut c),
    )
    .await
    .expect("force_stream completion must not deadlock on >4096 deltas")
    .unwrap();
    assert_eq!(turn.text.len(), 6000, "all 6000 text deltas folded");
    assert_eq!(turn.usage.prompt_tokens, 9);
    assert_eq!(turn.usage.completion_tokens, 6000);
    // Unconditional `price` on success: ctx.usage/cost reflect turn.usage.
    assert_eq!(c.usage.as_ref().map(|u| u.prompt_tokens), Some(9));
    assert!(
        c.cost > 0.0,
        "priced on success even when prompt_tokens > 0"
    );
    assert!(c.attempts.iter().any(|a| a.status == "ok"));
}

#[tokio::test]
async fn force_stream_via_stream_maps_stream_error_and_bills_partial() {
    let sse = [
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial answer\"}}]}",
        "",
        "data: {\"error\":{\"message\":\"boom from upstream\"}}",
        "",
        "",
    ]
    .join("\n")
    .into_bytes();
    let base = serve_once(200, vec![], sse).await;
    let gw = force_stream_gateway_for(&base);
    let (_, deps) = gw.router.resolve_group("g");
    let mut c = ctx(false);
    let err = gw
        .call_once(deps[0].clone(), key_ref("k0"), &mut c)
        .await
        .unwrap_err();
    assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
    assert!(!err.retryable, "kind=status maps to retryable=False");
    assert_eq!(err.message, "boom from upstream");
    // Partial usage/cost from the pump's _bill_partial was folded into ctx.
    let usage = c.usage.expect("partial usage billed on error");
    assert!(usage.prompt_tokens > 0 || usage.completion_tokens > 0);
}

// -- attempt-span telemetry and pump parity tests ------------------------

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Read one HTTP/1.1 request (headers + Content-Length body) from `sock`.
async fn read_http_head_and_body(
    sock: &mut tokio::net::TcpStream,
    pending: &mut Vec<u8>,
) -> Option<(String, Vec<u8>)> {
    loop {
        if let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
            let head_end = end + 4;
            let head = String::from_utf8_lossy(&pending[..end]).into_owned();
            let mut content_len = 0usize;
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if pending.len() >= head_end + content_len {
                let rest = pending.split_off(head_end + content_len);
                let body = pending[head_end..].to_vec();
                *pending = rest;
                return Some((head, body));
            }
        }
        let mut tmp = [0u8; 4096];
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        pending.extend_from_slice(&tmp[..n]);
    }
}

fn header_in(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.eq_ignore_ascii_case(name) {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

fn raw_http_response(
    status: u16,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    )
    .into_bytes();
    for (k, v) in extra_headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&body);
    out
}

/// Serve `responses` on consecutive connections, recording each request's
/// header block in arrival order.
async fn serve_sequence(
    responses: Vec<Vec<u8>>,
) -> (String, Arc<StdMutex<Vec<String>>>, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Arc::new(StdMutex::new(Vec::new()));
    let out_heads = heads.clone();
    let handle = tokio::spawn(async move {
        for resp in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut pending = Vec::new();
            if let Some((head, _)) = read_http_head_and_body(&mut sock, &mut pending).await {
                out_heads.lock().push(head);
            }
            let _ = sock.write_all(&resp).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), heads, handle)
}

fn router_with_rs(
    base_url: &str,
    tweak: impl FnOnce(&mut wiwi_config::models::RouterSettings),
) -> Arc<Router> {
    let mut providers = Vec::new();
    let mut model_list = Vec::new();
    for i in 0..2 {
        let name = format!("p{i}");
        providers.push(wiwi_config::models::ProviderDef {
            name: name.clone(),
            provider: wiwi_config::models::ProviderType::Openai,
            base_url: Some(base_url.to_string()),
            timeout_s: Some(5.0),
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys: vec![key_def(&format!("k{i}"))],
            alias_id: None,
        });
        let params: wiwi_config::models::DeploymentParams =
            serde_json::from_value(json!({"provider": name, "model": "gpt-test"})).unwrap();
        model_list.push(wiwi_config::models::ModelEntry {
            model_name: "g".into(),
            wiwi_params: params,
        });
    }
    let cfg = wiwi_config::models::WiwiConfig {
        providers,
        model_list,
        router_settings: {
            let mut rs = wiwi_config::models::RouterSettings::default();
            tweak(&mut rs);
            rs
        },
        general_settings: GeneralSettings::default(),
        wiwi_settings: WiwiSettings::default(),
        cache_settings: CacheSettings::default(),
        healer: HealerSettings::default(),
        telemetry: TelemetrySettings::default(),
        realtime: RealtimeSettings::default(),
    };
    Arc::new(Router::new(&cfg).unwrap())
}

async fn run_one_pump(
    gw: &Arc<Gateway>,
    dep: Arc<Deployment>,
    c: RequestContext,
) -> (RequestContext, Option<WiwiError>, Vec<dl::IRStreamDelta>) {
    let (q_tx, mut q_rx) = mpsc::channel::<dl::IRStreamDelta>(4096);
    let (ready_tx, ready_rx) = oneshot::channel::<Option<WiwiError>>();
    let pending = Arc::new(StdMutex::new(Vec::new()));
    let task = tokio::spawn({
        let gw = gw.clone();
        async move {
            gw.pump(
                dep,
                key_ref("k0"),
                c,
                q_tx,
                ready_tx,
                pending,
                PumpSpan::Own { attempt_offset: 0 },
                None,
            )
            .await
        }
    });
    let ready_result = tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("pump always signals ready")
        .expect("ready sender not dropped");
    let ret = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("pump exits")
        .expect("pump task did not panic");
    let mut deltas = Vec::new();
    while let Ok(d) = q_rx.try_recv() {
        deltas.push(d);
    }
    (ret, ready_result, deltas)
}

#[tokio::test]
async fn truncated_non_200_body_records_transport_read_error() {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut pending = Vec::new();
        let _ = read_http_head_and_body(&mut sock, &mut pending).await;
        let resp = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n{\"error\":";
        sock.write_all(resp).await.unwrap();
        let _ = sock.shutdown().await;
    });
    let gw = gateway_for(&format!("http://{addr}"), 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();
    let mut c = ctx(false);
    let err = gw
        .call_once(dep.clone(), key_ref("k0"), &mut c)
        .await
        .expect_err("truncated 500 body fails as transport error");
    assert_eq!(
        (err.status, err.etype.as_str()),
        (502, "api_connection_error")
    );
    assert!(err.retryable);
    assert_eq!(c.attempts.len(), 1);
    assert_eq!(c.attempts[0].status, "ReadError");
    assert_eq!(dep.inflight(), 0);
}

#[tokio::test]
async fn pump_empty_200_records_no_output_attempt_and_releases_inflight() {
    let resp = raw_http_response(200, "text/event-stream", &[], Vec::new());
    let (base, _, server) = serve_sequence(vec![resp]).await;
    let gw = gateway_for(&base, 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();
    assert_eq!(dep.inflight(), 0);
    let (ret, ready, _deltas) = run_one_pump(&gw, dep.clone(), ctx(true)).await;
    assert_eq!(ready.unwrap().status, 502);
    assert_eq!(ret.attempts.len(), 1);
    assert_eq!(ret.attempts[0].status, "no_output");
    assert!(ret.attempt_span.is_none());
    assert_eq!(dep.inflight(), 0);
    server.await.unwrap();
}

#[tokio::test]
async fn pump_401_refresh_records_both_attempts_and_ok_after_refresh() {
    let r401 = raw_http_response(
        401,
        "application/json",
        &[],
        br#"{"error":{"message":"token expired"}}"#.to_vec(),
    );
    let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
    let (base, heads, server) = serve_sequence(vec![r401, r200]).await;
    let gw = gateway_for(&base, 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();
    let dep_for_hook = dep.clone();
    gw.set_refresh_hook(
        "openai",
        Arc::new(move |_, label| {
            let dep = dep_for_hook.clone();
            Box::pin(async move {
                dep.provider
                    .update_key(&label, |k| k.secret = "sk-rotated".to_string());
                true
            })
        }),
    );
    let (ret, ready, _deltas) = run_one_pump(&gw, dep.clone(), ctx(true)).await;
    assert!(ready.is_none(), "pump became ready: {ready:?}");
    assert_eq!(
        ret.attempts
            .iter()
            .map(|a| a.status.as_str())
            .collect::<Vec<_>>(),
        vec!["http_401", "ok_after_refresh"]
    );
    assert!(ret.attempt_span.is_none());
    assert_eq!(dep.inflight(), 0);
    let u = ret.usage.as_ref().expect("stream priced");
    assert_eq!((u.prompt_tokens, u.completion_tokens), (3, 2));
    {
        let heads = heads.lock();
        assert_eq!(heads.len(), 2);
        assert!(header_in(&heads[1], "authorization")
            .unwrap_or_default()
            .contains("sk-rotated"));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn stream_failover_merges_failed_preconnect_attempt_records() {
    let r429 = raw_http_response(
        429,
        "application/json",
        &[("retry-after", "0")],
        br#"{"error":{"message":"rate limited"}}"#.to_vec(),
    );
    let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
    let (base, _, _server) = serve_sequence(vec![r429, r200]).await;
    let gw = Gateway::new(
        router_with_rs(&base, |rs| rs.num_retries = 0),
        cost_engine(),
        true,
    );
    let out = gw.stream(ctx(true));
    let mut rx = out.rx;
    let mut saw_end = false;
    while let Some(item) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("stream terminates")
    {
        if let StreamItem::Delta(dl::IRStreamDelta::StreamEnd) = item {
            saw_end = true;
        }
    }
    assert!(saw_end);
    let merged = out.handle.await.unwrap();
    assert_eq!(
        merged
            .attempts
            .iter()
            .map(|a| a.status.as_str())
            .collect::<Vec<_>>(),
        vec!["http_429", "ok"],
        "pre-connect failed pump attempt must reach ctx.attempts"
    );
}

#[tokio::test]
async fn pump_grace_drain_parses_post_cancel_usage_for_billing() {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut pending = Vec::new();
        let _ = read_http_head_and_body(&mut sock, &mut pending).await;
        let head =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let part1 = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n";
        sock.write_all(head).await.unwrap();
        sock.write_all(part1).await.unwrap();
        sock.flush().await.unwrap();
        let _ = sent_tx.send(());
        let _ = release_rx.await;
        let part2 = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";
        sock.write_all(part2).await.unwrap();
        sock.flush().await.unwrap();
        let _ = sock.shutdown().await;
    });
    let gw = Gateway::new(
        router_with_rs(&format!("http://{addr}"), |rs| {
            rs.stream_grace_drain_s = 2.0
        }),
        cost_engine(),
        true,
    );

    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();
    let mut c = ctx(true);
    let cancel = c.cancel_handle();
    c.set_cancel_handle(cancel.clone());
    let (q_tx, mut q_rx) = mpsc::channel::<dl::IRStreamDelta>(64);
    let (ready_tx, ready_rx) = oneshot::channel::<Option<WiwiError>>();
    let pending = Arc::new(StdMutex::new(Vec::new()));
    let pump_task = tokio::spawn({
        let gw = gw.clone();
        async move {
            gw.pump(
                dep,
                key_ref("k0"),
                c,
                q_tx,
                ready_tx,
                pending,
                PumpSpan::Own { attempt_offset: 0 },
                None,
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), sent_rx)
        .await
        .expect("server sent first chunk")
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), q_rx.recv())
        .await
        .expect("first content delta arrives")
        .expect("channel open");
    assert!(matches!(first, dl::IRStreamDelta::TextDelta(_)));
    assert!(ready_rx.await.unwrap().is_none());
    // Cancel with grace drain armed, then let upstream deliver usage tail.
    cancel.cancel();
    let _ = release_tx.send(());
    let ret = tokio::time::timeout(Duration::from_secs(5), pump_task)
        .await
        .expect("pump drains and exits")
        .unwrap();
    let u = ret.usage.expect("grace-drained usage priced");
    assert!(
        !u.estimated,
        "provider usage parsed during grace drain, got {u:?}"
    );
    assert_eq!((u.prompt_tokens, u.completion_tokens), (5, 7));
}

#[tokio::test]
async fn pump_adapter_stream_error_notes_stream_failure_and_failed_key() {
    let body =
        b"data: {\"error\":{\"message\":\"model exploded\",\"type\":\"api_error\"}}\n\n".to_vec();
    let r200 = raw_http_response(200, "text/event-stream", &[], body);
    let (base, _, _server) = serve_sequence(vec![r200]).await;
    let gw = gateway_for(&base, 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();
    let pname = dep.provider.name.clone();
    let (ret, ready, deltas) = run_one_pump(&gw, dep, ctx(true)).await;
    assert!(ready.is_none());
    assert!(ret.stream_failed_labels_for(&pname).contains("k0"));
    assert!(ret.usage.is_some(), "partial delivery priced");
    assert!(deltas.iter().any(|d| matches!(
        d,
        dl::IRStreamDelta::StreamError(e) if e.message == "model exploded"
    )));
}

// -- minimal OTLP protobuf reader for telemetry assertions ---------------

enum PbVal {
    Varint(u64),
    Bytes(Vec<u8>),
}

fn pb_varint(buf: &[u8], pos: &mut usize) -> u64 {
    let mut out = 0u64;
    let mut shift = 0;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        out |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    out
}

fn pb_fields(buf: &[u8]) -> Vec<(u32, PbVal)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let tag = pb_varint(buf, &mut pos);
        let field = (tag >> 3) as u32;
        match tag & 7 {
            0 => out.push((field, PbVal::Varint(pb_varint(buf, &mut pos)))),
            2 => {
                let len = pb_varint(buf, &mut pos) as usize;
                if pos + len > buf.len() {
                    break;
                }
                out.push((field, PbVal::Bytes(buf[pos..pos + len].to_vec())));
                pos += len;
            }
            1 => {
                if pos + 8 > buf.len() {
                    break;
                }
                pos += 8;
            }
            5 => {
                if pos + 4 > buf.len() {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }
    out
}

#[derive(Default, Debug)]
struct DecodedSpan {
    trace_id: Vec<u8>,
    span_id: Vec<u8>,
    parent_id: Option<Vec<u8>>,
    name: String,
    attrs: std::collections::HashMap<String, Value>,
    status_code: Option<u64>,
    status_message: Option<String>,
}

fn hex_str(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn pb_bytes(fields: Vec<(u32, PbVal)>, field: u32) -> Vec<Vec<u8>> {
    fields
        .into_iter()
        .filter_map(|(f, v)| match v {
            PbVal::Bytes(b) if f == field => Some(b),
            _ => None,
        })
        .collect()
}

fn decode_otlp_bodies(bodies: &[Vec<u8>]) -> Vec<DecodedSpan> {
    let mut spans = Vec::new();
    for body in bodies {
        for rs in pb_bytes(pb_fields(body), 1) {
            for ss in pb_bytes(pb_fields(&rs), 2) {
                for sp in pb_bytes(pb_fields(&ss), 2) {
                    let mut s = DecodedSpan::default();
                    for (sf, sv) in pb_fields(&sp) {
                        match (sf, sv) {
                            (1, PbVal::Bytes(b)) => s.trace_id = b,
                            (2, PbVal::Bytes(b)) => s.span_id = b,
                            (4, PbVal::Bytes(b)) => s.parent_id = Some(b),
                            (5, PbVal::Bytes(b)) => {
                                s.name = String::from_utf8_lossy(&b).into_owned();
                            }
                            (9, PbVal::Bytes(kv)) => {
                                let mut key = String::new();
                                let mut val = Value::Null;
                                for (kf, kval) in pb_fields(&kv) {
                                    match (kf, kval) {
                                        (1, PbVal::Bytes(kb)) => {
                                            key = String::from_utf8_lossy(&kb).into_owned();
                                        }
                                        (2, PbVal::Bytes(av)) => {
                                            for (af, aval) in pb_fields(&av) {
                                                match (af, aval) {
                                                    (1, PbVal::Bytes(sb)) => {
                                                        val = Value::String(
                                                            String::from_utf8_lossy(&sb)
                                                                .into_owned(),
                                                        );
                                                    }
                                                    (3, PbVal::Varint(n)) => {
                                                        val = json!(n as i64);
                                                    }
                                                    (2, PbVal::Varint(b)) => {
                                                        val = json!(b != 0);
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                s.attrs.insert(key, val);
                            }
                            (15, PbVal::Bytes(st)) => {
                                for (tf, tval) in pb_fields(&st) {
                                    match (tf, tval) {
                                        (2, PbVal::Bytes(mb)) => {
                                            s.status_message =
                                                Some(String::from_utf8_lossy(&mb).into_owned());
                                        }
                                        (3, PbVal::Varint(c)) => s.status_code = Some(c),
                                        _ => {}
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    spans.push(s);
                }
            }
        }
    }
    spans
}

async fn spawn_otlp_collector() -> (String, Arc<StdMutex<Vec<Vec<u8>>>>, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(StdMutex::new(Vec::new()));
    let sink = bodies.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let sink = sink.clone();
            tokio::spawn(async move {
                let mut pending = Vec::new();
                while let Some((_head, body)) =
                    read_http_head_and_body(&mut sock, &mut pending).await
                {
                    sink.lock().push(body);
                    if sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\n\r\n",
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                    let _ = sock.flush().await;
                }
            });
        }
    });
    (format!("http://{addr}/v1/traces"), bodies, handle)
}

static TRACER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct ResetGlobalTracer;
impl Drop for ResetGlobalTracer {
    fn drop(&mut self) {
        crate::telemetry::Tracer::global()
            .configure(&wiwi_config::models::TelemetrySettings::default());
    }
}

#[tokio::test]
async fn telemetry_nonstream_attempt_spans_propagate_and_report_outcomes() {
    use crate::telemetry::{span_to_any, Tracer};
    let _lock = TRACER_TEST_LOCK.lock().await;
    let _reset = ResetGlobalTracer;
    let (otlp_url, bodies, otlp_task) = spawn_otlp_collector().await;
    Tracer::global().configure(&wiwi_config::models::TelemetrySettings {
        enabled: true,
        endpoint: otlp_url,
        sample_ratio: 1.0,
        export_timeout_s: 2.0,
        ..Default::default()
    });
    assert!(Tracer::global().is_active());

    let r400 = raw_http_response(
        400,
        "application/json",
        &[],
        br#"{"error":{"message":"bad request"}}"#.to_vec(),
    );
    let r200 = raw_http_response(200, "application/json", &[], completion_body());
    let (base, heads, server) = serve_sequence(vec![r400, r200]).await;
    let gw = gateway_for(&base, 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();

    let root = Tracer::global().open("wiwi.request", Some("server"), None, &[]);
    let root_ctx = root.context();
    let mut c = ctx(false);
    c.span = Some(span_to_any(&root));

    let first = gw.call(dep.clone(), key_ref("k0"), &mut c).await;
    assert!(first.is_err());
    assert!(c.attempt_span.is_none());
    let second = gw.call(dep.clone(), key_ref("k0"), &mut c).await;
    assert!(second.is_ok());
    assert!(c.attempt_span.is_none());
    Tracer::global().close(&root, None, &[]);
    assert!(Tracer::global().force_flush(5000).await);
    Tracer::global().configure(&wiwi_config::models::TelemetrySettings::default());
    server.await.unwrap();
    otlp_task.abort();

    // Propagation on the wire: traceparent points at the root trace and
    // each request's own attempt span (distinct span ids, shared trace).
    let heads = heads.lock();
    assert_eq!(heads.len(), 2);
    let tp1 = header_in(&heads[0], "traceparent").expect("traceparent on request 1");
    let tp2 = header_in(&heads[1], "traceparent").expect("traceparent on request 2");
    let p1: Vec<&str> = tp1.split('-').collect();
    let p2: Vec<&str> = tp2.split('-').collect();
    assert_eq!(p1[1], root_ctx.trace_id_hex());
    assert_eq!(p2[1], root_ctx.trace_id_hex());
    assert_ne!(p1[2], p2[2], "each attempt has its own span");

    // The global tracer is process-wide: concurrently running non-tracing
    // gateway tests also emit spans to the currently configured exporter.
    // Only spans in THIS request's trace belong to this assertion.
    let root_trace = root_ctx.trace_id_hex();
    let spans = decode_otlp_bodies(&bodies.lock());
    let up: Vec<&DecodedSpan> = spans
        .iter()
        .filter(|s| s.name == "wiwi.upstream" && hex_str(&s.trace_id) == root_trace)
        .collect();
    assert_eq!(
        up.len(),
        2,
        "exactly two attempt spans in request trace exported"
    );
    let span_id_hex = |s: &DecodedSpan| hex_str(&s.span_id);
    let a1 = up
        .iter()
        .find(|s| p1[2] == span_id_hex(s))
        .copied()
        .expect("span 1 matches wire traceparent");
    let a2 = up
        .iter()
        .find(|s| p2[2] == span_id_hex(s))
        .copied()
        .expect("span 2 matches wire traceparent");
    assert_eq!(
        a1.parent_id.as_ref().map(|b| hex_str(b)),
        Some(root_ctx.span_id_hex())
    );
    assert_eq!(
        a2.parent_id.as_ref().map(|b| hex_str(b)),
        Some(root_ctx.span_id_hex())
    );
    assert_eq!(hex_str(&a1.trace_id), root_ctx.trace_id_hex());
    assert_eq!(a1.attrs.get("wiwi.attempt"), Some(&json!(1)));
    assert_eq!(a2.attrs.get("wiwi.attempt"), Some(&json!(2)));
    assert_eq!(
        a1.attrs.get("wiwi.deployment"),
        Some(&json!(format!("{}/{}", dep.group, dep.model_id)))
    );
    assert_eq!(a1.attrs.get("wiwi.provider"), Some(&json!("openai")));
    assert_eq!(
        a1.attrs.get("wiwi.attempt_status"),
        Some(&json!("http_400"))
    );
    assert_eq!(a1.status_code, Some(2));
    assert_eq!(a1.status_message.as_deref(), Some("http_500"));
    assert!(a1
        .attrs
        .get("wiwi.latency_ms")
        .and_then(Value::as_i64)
        .is_some());
    assert_eq!(a2.attrs.get("wiwi.attempt_status"), Some(&json!("ok")));
    assert_ne!(a2.status_code, Some(2), "ok attempt span is not ERROR");
}

#[tokio::test]
async fn telemetry_stream_401_refresh_reuses_one_attempt_span_with_ok_after_refresh() {
    use crate::telemetry::{span_to_any, Tracer};
    let _lock = TRACER_TEST_LOCK.lock().await;
    let _reset = ResetGlobalTracer;
    let (otlp_url, bodies, otlp_task) = spawn_otlp_collector().await;
    Tracer::global().configure(&wiwi_config::models::TelemetrySettings {
        enabled: true,
        endpoint: otlp_url,
        sample_ratio: 1.0,
        export_timeout_s: 2.0,
        ..Default::default()
    });

    let r401 = raw_http_response(
        401,
        "application/json",
        &[],
        br#"{"error":{"message":"token expired"}}"#.to_vec(),
    );
    let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
    let (base, heads, server) = serve_sequence(vec![r401, r200]).await;
    let gw = gateway_for(&base, 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();
    gw.set_refresh_hook("openai", Arc::new(|_, _| Box::pin(async { true })));

    let root = Tracer::global().open("wiwi.request", Some("server"), None, &[]);
    let mut c = ctx(true);
    c.span = Some(span_to_any(&root));
    let ret = gw
        .pump(
            dep,
            key_ref("k0"),
            c,
            mpsc::channel(4096).0,
            oneshot::channel().0,
            Arc::new(StdMutex::new(Vec::new())),
            PumpSpan::Own { attempt_offset: 0 },
            None,
        )
        .await;
    assert!(ret.attempt_span.is_none());
    Tracer::global().close(&root, None, &[]);
    assert!(Tracer::global().force_flush(5000).await);
    Tracer::global().configure(&wiwi_config::models::TelemetrySettings::default());
    server.await.unwrap();
    otlp_task.abort();

    let heads = heads.lock();
    assert_eq!(heads.len(), 2);
    let tp1 = header_in(&heads[0], "traceparent").expect("traceparent on 401 request");
    let tp2 = header_in(&heads[1], "traceparent").expect("traceparent on refresh request");
    assert_eq!(
        tp1, tp2,
        "401-refresh retry rebuilds headers with the SAME attempt span"
    );
    let p1: Vec<&str> = tp1.split('-').collect();

    let root_trace = root.context().trace_id_hex();
    let spans = decode_otlp_bodies(&bodies.lock());
    let up: Vec<&DecodedSpan> = spans
        .iter()
        .filter(|s| s.name == "wiwi.upstream" && hex_str(&s.trace_id) == root_trace)
        .collect();
    assert_eq!(
        up.len(),
        1,
        "one upstream attempt => one wiwi.upstream span in trace"
    );
    let s = up[0];
    assert_eq!(hex_str(&s.span_id), p1[2]);
    assert_eq!(hex_str(&s.trace_id), root.context().trace_id_hex());
    assert_eq!(
        s.parent_id.as_ref().map(|b| hex_str(b)),
        Some(root.context().span_id_hex())
    );
    assert_eq!(
        s.attrs.get("wiwi.attempt_status"),
        Some(&json!("ok_after_refresh"))
    );
    assert_ne!(s.status_code, Some(2));
}

#[tokio::test]
async fn telemetry_inherit_pump_uses_outer_span_without_opening_or_closing_it() {
    use crate::telemetry::{span_to_any, Tracer};
    let _lock = TRACER_TEST_LOCK.lock().await;
    let _reset = ResetGlobalTracer;
    let (otlp_url, bodies, otlp_task) = spawn_otlp_collector().await;
    Tracer::global().configure(&wiwi_config::models::TelemetrySettings {
        enabled: true,
        endpoint: otlp_url,
        sample_ratio: 1.0,
        export_timeout_s: 2.0,
        ..Default::default()
    });

    let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
    let (base, heads, server) = serve_sequence(vec![r200]).await;
    let gw = gateway_for(&base, 1);
    let (_, deps) = gw.router.resolve_group("g");
    let dep = deps[0].clone();

    let mut outer = ctx(true);
    let root = Tracer::global().open("wiwi.request", Some("server"), None, &[]);
    outer.span = Some(span_to_any(&root));
    let outer_span = attempt_span(&dep, &mut outer, 0);
    let outer_span_id = outer_span.context().span_id_hex();
    let root_trace = outer_span.context().trace_id_hex();

    let mut pump_ctx = outer.fork();
    pump_ctx.attempt_span = outer.attempt_span.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<Option<WiwiError>>();
    let ret = gw
        .pump(
            dep,
            key_ref("k0"),
            pump_ctx,
            mpsc::channel(4096).0,
            ready_tx,
            Arc::new(StdMutex::new(Vec::new())),
            PumpSpan::Inherit,
            None,
        )
        .await;
    assert!(ready_rx.await.unwrap().is_none());
    assert!(ret.usage.is_some());
    assert!(
        outer_span.is_recording(),
        "Inherit pump must not close the caller's attempt span"
    );
    Tracer::global().close(&outer_span, None, &[]);
    Tracer::global().close(&root, None, &[]);
    assert!(Tracer::global().force_flush(5000).await);
    Tracer::global().configure(&wiwi_config::models::TelemetrySettings::default());
    server.await.unwrap();
    otlp_task.abort();

    let heads = heads.lock();
    let tp = header_in(&heads[0], "traceparent").expect("traceparent propagated");
    let p: Vec<&str> = tp.split('-').collect();
    assert_eq!(p[1], root_trace);
    assert_eq!(p[2], outer_span_id);

    let spans = decode_otlp_bodies(&bodies.lock());
    let up: Vec<&DecodedSpan> = spans
        .iter()
        .filter(|s| s.name == "wiwi.upstream" && hex_str(&s.trace_id) == root_trace)
        .collect();
    assert_eq!(up.len(), 1, "no second attempt span opened by Inherit pump");
    assert_eq!(hex_str(&up[0].span_id), outer_span_id);
}

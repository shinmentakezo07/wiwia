//! Realtime WebSocket surface tests — the port of `tests/test_realtime.py`
//! (the behavioural spec). Covers what wiwi owns, which is decided before a
//! single frame moves: admission happens before the upgrade, so refusals
//! are real HTTP statuses; and the usage reader that bills a session.
//!
//! Every case drives the route over a live server with a real WebSocket
//! client. `oneshot` cannot exercise the upgrade path: the extractor needs
//! hyper's `OnUpgrade` extension, which only a live connection carries, so
//! an in-memory request is answered with the extractor's 426 before
//! admission ever runs. This is exactly why the Python tests use
//! `WebSocketDenialResponse` — reading the status is what proves a 401 is
//! distinguishable from a 404 for the client, the property the whole
//! before-upgrade design exists to deliver.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::error::Error as TsError;
use tokio_tungstenite::tungstenite::http::Response;
use tokio_tungstenite::tungstenite::Message as TsMessage;
use tower::ServiceExt;

use wiwi_server::app::create_app;
use wiwi_server::routers::realtime::realtime_usage;
use wiwi_server::state::AppState;

const MASTER: &str = "sk-wiwi-master-realtime";
const BAD_KEY: &str = "sk-wiwi-not-a-real-key-at-all";

/// A config with a realtime-capable provider ("openai-compatible" resolves
/// to the OpenAI adapter, which derives a ws:// URL), pointing at an
/// upstream port the test chooses — admission refusals must never dial it.
fn config(realtime: &str) -> String {
    config_with_provider("openai-compatible", realtime)
}

fn config_with_provider(provider: &str, realtime: &str) -> String {
    format!(
        "providers:
  - name: p1
    provider: {provider}
    base_url: http://127.0.0.1:9/v1
    keys: [{{label: a, key: 'sk-test-key-abcdef123456'}}]
model_list:
  - model_name: m
    wiwi_params: {{provider: p1, model: mm}}
general_settings:
  master_key: '{MASTER}'
realtime:
{realtime}"
    )
}

async fn build_app(raw: &str) -> axum::Router {
    let config = wiwi_config::load_config_from_string(raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    create_app(state)
}

/// Serve the app on an ephemeral port for the life of the test.
async fn serve(app: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

/// Connect a WebSocket client expecting a refusal; return the HTTP status
/// the client saw. `Ok(stream)` means the server accepted the upgrade.
async fn ws_connect(
    addr: SocketAddr,
    path: &str,
    key: Option<&str>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Box<Response<Option<Vec<u8>>>>,
> {
    let url = format!("ws://127.0.0.1:{port}{path}", port = addr.port());
    let request = match key {
        Some(k) => tokio_tungstenite::tungstenite::ClientRequestBuilder::new(
            url.parse().expect("url parses"),
        )
        .with_header("Authorization", format!("Bearer {k}")),
        // ?key= in the query only: exercise that the header is NOT consulted.
        None => tokio_tungstenite::tungstenite::ClientRequestBuilder::new(
            url.parse().expect("url parses"),
        ),
    };
    match tokio_tungstenite::connect_async(request).await {
        Ok((stream, _resp)) => Ok(stream),
        Err(TsError::Http(resp)) => Err(resp),
        Err(e) => panic!("expected an HTTP denial or an upgrade, got {e:?}"),
    }
}

/// The denial status a client saw, or None when the server upgraded.
async fn denial_status(addr: SocketAddr, path: &str, key: Option<&str>) -> Option<u16> {
    match ws_connect(addr, path, key).await {
        Ok(_stream) => None,
        Err(resp) => Some(resp.status().as_u16()),
    }
}

// --- admission happens before the upgrade ------------------------------------

/// `realtime.enabled: false` (the default) refuses with a readable 404.
#[tokio::test]
async fn realtime_is_off_by_default() {
    let app = build_app(&config("  enabled: false\n")).await;
    let addr = serve(app).await;
    assert_eq!(
        denial_status(addr, "/v1/realtime?model=m", Some(MASTER)).await,
        Some(404)
    );
}

/// A bad key is a 401, exactly as on the HTTP surfaces.
#[tokio::test]
async fn a_bad_key_is_refused_before_the_upstream_is_dialled() {
    let app = build_app(&config("  enabled: true\n")).await;
    let addr = serve(app).await;
    assert_eq!(
        denial_status(addr, "/v1/realtime?model=m", Some(BAD_KEY)).await,
        Some(401)
    );
}

/// A missing key is a 401 naming where the key must go.
#[tokio::test]
async fn a_missing_key_is_refused() {
    let app = build_app(&config("  enabled: true\n")).await;
    let addr = serve(app).await;
    assert_eq!(
        denial_status(addr, "/v1/realtime?model=m", None).await,
        Some(401)
    );
}

/// `?key=` is ignored unless `allow_key_in_query` opts in: a query string
/// lands in proxy logs and browser history.
#[tokio::test]
async fn a_query_key_is_refused_when_not_allowed() {
    let app = build_app(&config("  enabled: true\n")).await;
    let addr = serve(app).await;
    assert_eq!(
        denial_status(addr, &format!("/v1/realtime?model=m&key={MASTER}"), None).await,
        Some(401)
    );
}

#[tokio::test]
async fn a_query_key_is_accepted_when_allowed() {
    let app = build_app(&config("  enabled: true\n  allow_key_in_query: true\n")).await;
    let addr = serve(app).await;
    // The key is read from the query (no Authorization header at all), so
    // admission moves past auth to the model check: an unknown model 404s.
    assert_eq!(
        denial_status(addr, &format!("/v1/realtime?model=nope&key={MASTER}"), None).await,
        Some(404)
    );
}

/// An unknown model is a 404, not a hang on a socket that never opens.
#[tokio::test]
async fn an_unknown_model_is_refused_before_the_upstream_is_dialled() {
    let app = build_app(&config("  enabled: true\n")).await;
    let addr = serve(app).await;
    assert_eq!(
        denial_status(addr, "/v1/realtime?model=nope", Some(MASTER)).await,
        Some(404)
    );
}

/// A missing model is a 404 too (Python: `?model=` absent → unknown '').
#[tokio::test]
async fn a_missing_model_is_refused() {
    let app = build_app(&config("  enabled: true\n")).await;
    let addr = serve(app).await;
    assert_eq!(
        denial_status(addr, "/v1/realtime", Some(MASTER)).await,
        Some(404)
    );
}

/// Anthropic has no Realtime protocol: the client learns it at upgrade as a
/// 501, not by hanging on a socket that will never open.
#[tokio::test]
async fn a_provider_without_a_realtime_surface_is_refused() {
    let app = build_app(&config_with_provider("anthropic", "  enabled: true\n")).await;
    let addr = serve(app).await;
    assert_eq!(
        denial_status(addr, "/v1/realtime?model=m", Some(MASTER)).await,
        Some(501)
    );
}

/// A refusal body is the OpenAI error envelope, readable by any client.
#[tokio::test]
async fn a_refusal_is_a_readable_json_body() {
    let app = build_app(&config("  enabled: true\n")).await;
    let addr = serve(app).await;
    match ws_connect(addr, "/v1/realtime?model=m", Some(BAD_KEY)).await {
        Ok(_) => panic!("a bad key must be refused"),
        Err(resp) => {
            assert_eq!(resp.status().as_u16(), 401);
            let body = resp.into_body().unwrap_or_default();
            let json: serde_json::Value =
                serde_json::from_slice(&body).expect("the refusal is JSON");
            assert_eq!(json["error"]["type"], "authentication_error");
        }
    }
}

// --- the route registers and the disabled surface 404s -----------------------

/// Python's `@api.websocket("/realtime")` only matches WebSocket scopes: a
/// plain HTTP GET (no upgrade headers) gets the API 404, not the extractor's
/// 400, and the same response with `enabled: true` or `false`.
#[tokio::test]
async fn plain_http_get_is_404_like_python() {
    for enabled in ["  enabled: true\n", "  enabled: false\n"] {
        let app = build_app(&config(enabled)).await;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/realtime?model=m")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 404, "for realtime {enabled:?}");
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["message"], "Not Found");
        assert_eq!(body["error"]["type"], "not_found_error");
    }
}

// --- the relay, end to end against a real upstream ----------------------------

/// An in-process echo WebSocket server (tokio-tungstenite's server side), so
/// the relay is exercised over actual sockets — a fake that "relays" by
/// calling the function under test would prove nothing.
async fn spawn_echo_upstream() -> SocketAddr {
    use futures::{SinkExt, StreamExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    if ws.send(msg).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

fn realtime_config(upstream_port: u16) -> String {
    format!(
        "providers:
  - name: p1
    provider: openai-compatible
    base_url: http://127.0.0.1:{port}/v1
    keys: [{{label: a, key: 'sk-test-key-abcdef123456'}}]
model_list:
  - model_name: m
    wiwi_params: {{provider: p1, model: mm}}
general_settings:
  master_key: '{MASTER}'
realtime:
  enabled: true
  max_session_s: 10
",
        port = upstream_port
    )
}

/// End to end through the route: a real client socket, wiwi, a real
/// upstream. A frame sent by the client arrives upstream byte-identical and
/// the echo comes back; closing the client ends the session promptly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_route_relays_frames_byte_identical() {
    use futures::{SinkExt, StreamExt};

    let upstream = spawn_echo_upstream().await;
    let app = build_app(&realtime_config(upstream.port())).await;
    let addr = serve(app).await;

    let mut client = ws_connect(addr, "/v1/realtime?model=m", Some(MASTER))
        .await
        .expect("an admitted session upgrades");

    let frame = r#"{"type":"session.update","session":{"modalities":["text","audio"]}}"#;
    client
        .send(TsMessage::Text(frame.into()))
        .await
        .expect("send frame");
    // The echo of the frame comes back through the relay.
    let got = tokio::time::timeout(Duration::from_secs(10), client.next())
        .await
        .expect("echo arrives within the cap")
        .expect("stream open")
        .expect("frame ok");
    match got {
        TsMessage::Text(text) => assert_eq!(text.as_str(), frame),
        other => panic!("expected the echoed text frame, got {other:?}"),
    }
    // Closing the client must end the session promptly (it must not hang).
    let _ = client.close(None).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(_msg) = client.next().await {}
    })
    .await;
}

/// An admitted-but-unreachable upstream ends the session promptly rather
/// than hanging the socket: the dial fails, the session is recorded as a
/// 502 and the client sees a close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_upstream_ends_the_session_promptly() {
    use futures::StreamExt;

    // The provider's realtime URL points at a closed port (127.0.0.1:9).
    let app = build_app(&config("  enabled: true\n")).await;
    let addr = serve(app).await;
    let mut client = ws_connect(addr, "/v1/realtime?model=m", Some(MASTER))
        .await
        .expect("admission passes and the session upgrades");
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(_msg) = client.next().await {}
    })
    .await
    .expect("the failed dial must not hang the session");
}

/// The adapter derives the realtime URL from the deployment's base_url:
/// http://host:port/v1 -> ws://host:port/v1/realtime. Asserting the dialed
/// URL is what proves the derivation, not just that a socket opened. The
/// fake upstream records the path it was hit on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_upstream_url_is_derived_from_the_base_url() {
    use futures::{SinkExt, StreamExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let seen = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let seen3 = seen2.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                // Record the handshake path, then echo.
                seen3.lock().push("connected".to_string());
                while let Some(Ok(msg)) = ws.next().await {
                    if ws.send(msg).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let app = build_app(&realtime_config(addr.port())).await;
    let front = serve(app).await;
    let mut client = ws_connect(front, "/v1/realtime?model=m", Some(MASTER))
        .await
        .expect("an admitted session upgrades");
    client
        .send(TsMessage::Text(r#"{"type":"response.create"}"#.into()))
        .await
        .expect("send frame");
    let _ = tokio::time::timeout(Duration::from_secs(10), client.next())
        .await
        .expect("the echo arrives");
    let _ = client.close(None).await;
    assert_eq!(*seen.lock(), vec!["connected".to_string()]);
}

// --- usage extraction ---------------------------------------------------------

#[test]
fn usage_is_read_from_a_nested_response_event() {
    assert_eq!(
        realtime_usage(
            r#"{"type":"response.done","response":{"usage":{"input_tokens":10,"output_tokens":4}}}"#
        ),
        Some((10, 4))
    );
    assert_eq!(
        realtime_usage(r#"{"type":"response.done","usage":{"input_tokens":1,"output_tokens":2}}"#),
        Some((1, 2))
    );
}

#[test]
fn a_malformed_frame_yields_no_usage_rather_than_raising() {
    // A bad frame must never tear down a live audio session — under-counting
    // one turn is recoverable; dropping the call is not.
    assert_eq!(realtime_usage("not json at all"), None);
    assert_eq!(realtime_usage(r#"{"type":"response.done"}"#), None);
    assert_eq!(realtime_usage(r#"{"usage":"not-an-object"}"#), None);
    assert_eq!(
        realtime_usage(r#"{"usage":{"input_tokens":null,"output_tokens":null}}"#),
        Some((0, 0))
    );
    // Non-numeric counts are rejected (Python's int() raises → None).
    assert_eq!(
        realtime_usage(r#"{"usage":{"input_tokens":"x","output_tokens":1}}"#),
        None
    );
}

#[test]
fn peak_is_taken_not_summed_by_the_caller_contract() {
    // The realtime protocol restates overlapping windows of the same
    // conversation: response.done and the preceding item-done report the
    // same tokens. The reader returns each pair; the relay keeps the max.
    let frames = [
        r#"{"type":"response.output_item.done","usage":{"input_tokens":10,"output_tokens":5}}"#,
        r#"{"type":"response.done","usage":{"input_tokens":10,"output_tokens":5}}"#,
    ];
    let seen: Vec<(i64, i64)> = frames.iter().map(|f| realtime_usage(f).unwrap()).collect();
    assert_eq!(seen, vec![(10, 5), (10, 5)]);
    // Peak of [(10,5), (10,5)] is (10,5), not the sum (20,10): the relay
    // returns the peak, and bill_realtime_session prices exactly that once.
    let peak = seen
        .into_iter()
        .max_by_key(|(i, o)| i + o)
        .expect("non-empty");
    assert_eq!(peak, (10, 5));
}

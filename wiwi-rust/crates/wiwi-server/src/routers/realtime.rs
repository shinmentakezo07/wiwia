//! Port of `wiwi/server/routers/realtime.py` + `wiwi/server/services/realtime.py`
//! — the realtime WebSocket surface (spec E).
//!
//! ## Admission before upgrade
//!
//! Every admission decision (auth, model exists, unpriced gate, model
//! allowlist, rate/TPM) happens BEFORE the 101 upgrade. Once the client has
//! seen 101 it believes it has a session, and a refusal after that point can
//! only arrive as a close frame the client cannot map to a status. Refusing
//! before `on_upgrade` lets axum answer with a real HTTP error response, so
//! a bad key is a readable 401 and an unknown model a readable 404, exactly
//! as on the request/response surfaces. (Python had to hand-write a
//! `websocket.http.response.start` pair for the same property; axum gives it
//! to us for free — returning `Err(response)` from the handler before
//! `on_upgrade` is a plain HTTP answer.)
//!
//! ## The relay
//!
//! Frames pass through byte-for-byte in both directions. The realtime
//! session protocol is stateful and ordered — `session.update` mutates
//! server-side state that later turns depend on, and conversation items are
//! referenced rather than resent — so wiwi reads it and never rewrites it.
//!
//! ## Billing
//!
//! Billed on the *peak* usage the upstream reported, not the sum of its
//! events, and charged exactly once at close (the protocol restates
//! overlapping windows of the same conversation across several events;
//! summing would inflate every multi-turn session). A session that produced
//! no usage event is still logged — the missing usage is itself the thing
//! an operator has to be able to see — and counted in
//! [`REALTIME_USAGE_MISSING`] (surfaced on `/health` and `/metrics`).
//!
//! ## Ordering invariants ported from the Python (AUDIT #345/#347/#655)
//!
//! * bill BEFORE releasing the deployment's estimated slot — `settle_tokens`
//!   resolves the rpm/tpm event by `ctx.request_id`, so refunding first drops
//!   the event and lets a successful session escape the deployment's rpm cap;
//! * a session that passed admission and never reached the upstream is a
//!   502 row, not a silent close;
//! * the key-level rpm/tpm reservation is released (never served) or
//!   confirmed with actual tokens (served), never both and never neither.

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{connect_async_tls_with_config, MaybeTlsStream};

use wiwi_auth::AuthInfo;
use wiwi_config::models::{RealtimeSettings, UnpricedModelPolicy};
use wiwi_context::{RequestContext, Surface};
use wiwi_ir::Usage;
use wiwi_logging::events::ProxyLevel;
use wiwi_router::Deployment;

/// The upstream-side message type (tokio-tungstenite re-exports tungstenite).
type TsMessage = tokio_tungstenite::tungstenite::Message;

use crate::app::{bearer_token, SharedState};
use crate::state::AppState;

/// Process-lifetime realtime loss counter, surfaced on `/health` next to
/// `spend_charge_failures` and on `/metrics` as `wiwi_realtime_usage_missing_total`.
/// It cannot be derived from the request-log ring: a session wiwi could not
/// price is precisely one that is *absent* from it, so without a counter the
/// gap between wiwi's books and the upstream's is invisible (AUDIT #347).
pub static REALTIME_USAGE_MISSING: AtomicI64 = AtomicI64::new(0);

/// How long the upstream pump is given to deliver a trailing frame after
/// `max_session_s` cuts the session. `response.done` — the frame that carries
/// the turn's usage, and always the LAST frame of that turn — is exactly the
/// one a cap firing mid-turn is likely to interrupt, so cancelling both pumps
/// the instant the cap fires bills real tokens at $0.
const RT_USAGE_GRACE_S: f64 = 0.75;

/// The route is always registered, mirroring Python (which mounts the
/// WS route unconditionally and refuses pre-accept with a readable 404 when
/// `realtime.enabled` is off). A disabled surface must 404 — never accept
/// and never hang — and `realtime.enabled` is the only switch.
pub fn router() -> Router<SharedState> {
    Router::new().route("/v1/realtime", any(realtime_endpoint))
}

/// The one query shape the route reads (axum's `Query` would 400 on
/// malformed input before our admission could answer a dialect-correct
/// refusal; the Python reads query params by hand, so we parse by hand).
#[derive(Default)]
struct RealtimeQuery {
    model: String,
    session_id: String,
    key: String,
}

fn parse_query(raw: &str) -> RealtimeQuery {
    let mut q = RealtimeQuery::default();
    for pair in raw.split('&') {
        let mut it = pair.splitn(2, '=');
        let name = it.next().unwrap_or("");
        let value = it.next().unwrap_or("");
        // Percent-decode minimally: the values that matter (model names,
        // key material) are printable ASCII in practice; %XX still decodes.
        let decoded = percent_decode(value);
        match name {
            "model" => q.model = decoded.trim().to_string(),
            "session_id" => q.session_id = decoded.trim().chars().take(128).collect(),
            "key" => q.key = decoded.trim().to_string(),
            _ => {}
        }
    }
    q
}

/// Percent-decode `%XX` and `+` (application/x-www-form-urlencoded, which
/// is what a query string carries).
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = &raw[i + 1..i + 3];
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// An admission refusal: a real HTTP status with an OpenAI-Chat-shaped body
/// (the realtime surface is OpenAI-shaped; Python uses
/// `openai_chat.error_body` for the same reason).
struct Refuse {
    status: u16,
    etype: &'static str,
    message: String,
    retry_after: Option<f64>,
}

fn refuse(status: u16, etype: &'static str, message: impl Into<String>) -> Refuse {
    Refuse {
        status,
        etype,
        message: message.into(),
        retry_after: None,
    }
}

impl IntoResponse for Refuse {
    fn into_response(self) -> axum::response::Response {
        let body = wiwi_wire::openai_chat::error_body(self.status, self.etype, &self.message);
        let mut headers: Vec<(&str, String)> = Vec::new();
        if let Some(r) = self.retry_after {
            headers.push(("retry-after", format!("{}", r.max(1.0) as u64)));
        }
        crate::app::json_response(self.status, Value::Object(body), &headers)
    }
}

/// The `WebSocketUpgrade` extractor rejects non-WebSocket requests (400/405).
/// Python's `@api.websocket("/realtime")` only matches WebSocket scopes: plain
/// HTTP GET falls through to the `/v1` JSON 404, while a real upgrade attempt
/// with broken handshake headers surfaces the extractor's rejection.
type Upgrade = Result<WebSocketUpgrade, WebSocketUpgradeRejection>;

async fn realtime_endpoint(
    State(state): State<SharedState>,
    method: axum::http::Method,
    upgrade: Upgrade,
    headers: HeaderMap,
    raw_query: RawQuery,
) -> axum::response::Response {
    let ws = match upgrade {
        Ok(ws) => ws,
        Err(rej) => {
            let ws_attempt = headers
                .get(axum::http::header::UPGRADE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
                || headers.contains_key("sec-websocket-key");
            if ws_attempt {
                return rej.into_response();
            }
            if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
                return crate::app::json_response(
                    404,
                    Value::Object(wiwi_wire::openai_chat::error_body(
                        404,
                        "not_found_error",
                        "Not Found",
                    )),
                    &[("cache-control", "no-store".to_string())],
                );
            }
            return crate::app::json_response(
                405,
                serde_json::json!({"detail": "Method Not Allowed"}),
                &[],
            );
        }
    };
    let query = parse_query(raw_query.0.as_deref().unwrap_or(""));

    match admit(&state, &headers, &query).await {
        Ok(admission) => {
            // From here the session exists upstream; every path must close it.
            ws.on_upgrade(move |socket| async move {
                realtime_session(socket, state, admission).await;
            })
        }
        Err(r) => {
            tracing::warn!(status = r.status, error_type = r.etype, "realtime_refused");
            state.logs.log_proxy(
                ProxyLevel::Warn,
                format!("realtime refused {} {}: {}", r.status, r.etype, r.message),
                "",
            );
            r.into_response()
        }
    }
}

/// Everything a relayed session needs, resolved at admission time.
struct Admission {
    info: AuthInfo,
    ctx: RequestContext,
    dep: Arc<Deployment>,
    url: String,
    secret: String,
    settings: RealtimeSettings,
}

/// The full admission sequence. Every refusal here is returned BEFORE
/// `on_upgrade`, so the client sees a real HTTP status (see the module docs).
async fn admit(
    state: &AppState,
    headers: &HeaderMap,
    query: &RealtimeQuery,
) -> Result<Admission, Refuse> {
    let rt = state.config.read().await.realtime.clone();
    if !rt.enabled {
        return Err(refuse(
            404,
            "invalid_request_error",
            "the realtime surface is disabled (realtime.enabled=false)",
        ));
    }

    // Credential: Authorization: Bearer …, then x-api-key, then (only when
    // allowed) ?key=. A query string lands in proxy logs, browser history
    // and access logs, so `allow_key_in_query` is off by default.
    let mut token = bearer_token(headers);
    if token.is_empty() && rt.allow_key_in_query {
        token = query.key.clone();
    }
    if token.is_empty() {
        let hint = if rt.allow_key_in_query {
            ""
        } else {
            " (realtime.allow_key_in_query is off, so ?key= is not accepted)"
        };
        return Err(refuse(
            401,
            "authentication_error",
            format!("missing API key; send it in Authorization or x-api-key{hint}"),
        ));
    }

    let model = query.model.clone();
    let auth = state.auth.read().await.clone();
    let Some(auth) = auth else {
        return Err(refuse(500, "api_error", "gateway not initialized"));
    };
    let info = match auth.authenticate(&token).await {
        Ok(Some(i)) => i,
        _ => return Err(refuse(401, "authentication_error", "invalid API key")),
    };
    let now = wiwi_recovery::wall_clock();
    if info.disabled || info.expires_at.is_some_and(|e| now > e) {
        // Python realtime.py folds disabled/expired into "invalid API key"
        // rather than the HTTP surface's distinct message.
        return Err(refuse(401, "authentication_error", "invalid API key"));
    }
    if info.over_budget() {
        return Err(refuse(
            402,
            "budget_exceeded",
            format!(
                "budget exhausted ({:.4}/{})",
                info.spend_to_date,
                info.max_budget.unwrap_or(0.0)
            ),
        ));
    }

    // The unpriced-model gate (AUDIT #323). A deliberate mirror of
    // `authenticate()`, not a shared helper: the HTTP closure renders its
    // verdict as a dialect error body and this one cannot reuse it. It MUST
    // stay in lockstep — the guard, the `model != "*"` scope and the
    // `max_budget is not None` narrowing alike. Without it, a budget-capped
    // key refused on /v1/chat/completions was admitted over WS, the session
    // priced at $0, and the cap never tripped (AUDIT #347).
    let policy = state
        .config
        .read()
        .await
        .general_settings
        .unpriced_model_policy;
    if !model.is_empty()
        && model != "*"
        && info.max_budget.is_some()
        && policy == UnpricedModelPolicy::Reject
        && model_group_is_unpriced(state, &model)
    {
        return Err(refuse(
            503,
            "unpriced_model_error",
            format!(
                "model '{model}' has no pricing entry; budget-capped keys are refused \
                 until an admin prices it (general_settings.unpriced_model_policy=reject)"
            ),
        ));
    }
    if !info.models.is_empty() && !model.is_empty() && model != "*" && !info.models.contains(&model)
    {
        return Err(refuse(
            403,
            "permission_error",
            format!("key not allowed for model '{model}'"),
        ));
    }

    let (group, deps) = state.router.resolve_group(&model);
    let (Some(group), deps) = (group, deps) else {
        return Err(refuse(
            404,
            "invalid_request_error",
            format!("unknown model '{model}'; pass ?model=<group>"),
        ));
    };
    if deps.is_empty() {
        return Err(refuse(
            404,
            "invalid_request_error",
            format!("unknown model '{model}'; pass ?model=<group>"),
        ));
    }

    let mut ctx = RequestContext::new(Surface::Chat, wiwi_ir::Request::new(model.clone()));
    // Python sets `auth=info` and `group=group_name` on the session's
    // RequestContext: `pick_deployment` reads `ctx.auth` for key-scoped routing
    // decisions, and `build_log_event` reads `key_id`/`key_alias` from
    // `ctx.auth` and `model_group` from `ctx.group`.
    ctx.auth = Some(Arc::new(info.clone()));
    ctx.group = Some(group.clone());
    // `session_id` from the query, else the `x-wiwi-session-id` header — a
    // routing hint the client controls, never an authorization input.
    let session_id = if query.session_id.is_empty() {
        headers
            .get("x-wiwi-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(128).collect::<String>())
    } else {
        Some(query.session_id.clone())
    };
    if let Some(sid) = session_id {
        ctx.session_id = Some(sid);
    }

    // The deployment pick reuses pick_deployment wholesale, so cooldowns,
    // probation, rpm/tpm, the concurrency cap, the priority lane and
    // session affinity all apply to realtime sessions exactly as they do to
    // HTTP requests. No separate admission path to keep in sync.
    let dep = match state
        .router
        .pick_deployment(&deps, &mut ctx, &HashSet::new())
    {
        Some(d) => d,
        None => {
            let shed = ctx.metadata.get("shed_reason").and_then(Value::as_str) == Some("inflight");
            return Err(if shed {
                refuse(
                    503,
                    "server_overloaded",
                    format!("all deployments for '{group}' are at their concurrency limit"),
                )
            } else {
                refuse(
                    503,
                    "service_unavailable",
                    format!("no healthy deployment for '{group}'"),
                )
            });
        }
    };

    let (key, _retry_in) = dep
        .provider
        .pick_key(&HashSet::new(), state.router.probation_weight);
    let Some(key) = key else {
        dep.release_slot(&ctx.request_id);
        return Err(refuse(
            503,
            "service_unavailable",
            format!("no available key for '{}'", dep.provider.name),
        ));
    };

    let url = match wiwi_providers::registry::get_adapter(&dep.provider.provider_type) {
        Some(adapter) => adapter.realtime_url(&dep.provider.base_url),
        None => None,
    };
    let Some(url) = url else {
        dep.release_slot(&ctx.request_id);
        return Err(refuse(
            501,
            "not_implemented",
            format!(
                "provider type '{}' has no realtime surface",
                dep.provider.provider_type
            ),
        ));
    };

    // Key-level RPM/TPM. Reserved with est_tokens=0 and reconciled exactly
    // once, after the session, below: the limiter replaces the reservation
    // tagged with `ctx.request_id` rather than appending beside it, so
    // however long the session ran its tokens are counted once, never twice.
    // Placed after the deployment/key/url lookups so the only thing between
    // the reservation and the session itself is this one refusal (AUDIT #347).
    let (allowed, retry_after) = state
        .limiter
        .check(&info.key_id, info.rpm, info.tpm, 0, &ctx.request_id)
        .await;
    if !allowed {
        dep.release_slot(&ctx.request_id);
        let mut r = refuse(
            429,
            "rate_limit_error",
            format!("rate limit exceeded, retry in {retry_after}s"),
        );
        r.retry_after = Some(retry_after.max(0) as f64);
        return Err(r);
    }

    Ok(Admission {
        info,
        ctx,
        dep,
        url,
        secret: key.secret,
        settings: rt,
    })
}

/// Port of `_model_group_is_unpriced`: true when nothing in the group's
/// deployment set has a pricing row. An unresolvable deployment would cost
/// nothing either, so it counts as unpriced; false when any deployment is
/// priced — the gateway may legally route there.
fn model_group_is_unpriced(state: &AppState, group: &str) -> bool {
    let (_, deps) = state.router.resolve_group(group);
    if deps.is_empty() {
        return true;
    }
    let cost = state.cost.read();
    for dep in &deps {
        let model_key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
        // Python checks `cost._lookup(...)` directly (presence of a pricing
        // row), not the priced amount.
        if cost
            .resolve(
                &model_key,
                Some(dep.provider.provider_type.as_str()),
                Some(dep.provider.name.as_str()),
            )
            .is_some()
        {
            return false;
        }
    }
    true
}

/// The admitted session: dial upstream, relay both ways, then bill exactly
/// once. Structured to mirror the Python route body's post-admission half.
async fn realtime_session(socket: WebSocket, state: SharedState, admission: Admission) {
    let Admission {
        info,
        mut ctx,
        dep,
        url,
        secret,
        settings,
    } = admission;

    tracing::info!(
        request_id = %ctx.request_id,
        model_group = %ctx.group.clone().unwrap_or_default(),
        provider = %dep.provider.name,
        "realtime_session_started"
    );

    // Hold the slot for the whole session, not one turn.
    dep.increment_inflight();
    let mut usage: Option<(i64, i64)> = None;
    let mut status: u16 = 200;
    let mut stop_reason = "realtime_session";
    // `open_timeout=10.0` in Python's `websockets.connect` bounds ONLY the
    // upstream handshake — never the relay. Wrapping the relay in that 10 s
    // deadline killed every session longer than 10 s as a phantom 502 and
    // discarded its accumulated peak usage. The relay's own duration bound is
    // `max_session_s` inside `realtime_relay`.
    let dialed = async {
        let request = build_upstream_request(&url, &secret).map_err(|e| e.to_string())?;
        // Python's websockets.connect: max_size=16 MiB.
        let config = WebSocketConfig::default().max_message_size(Some(16 * 1024 * 1024));
        tokio::time::timeout(
            Duration::from_secs(10),
            connect_async_tls_with_config(request, Some(config), false, None),
        )
        .await
        .map_err(|_| "open timeout".to_string())?
        .map(|(upstream, _resp)| upstream)
        .map_err(|e| e.to_string())
    }
    .await;
    match dialed {
        Ok(upstream) => {
            usage = realtime_relay(socket, upstream, &settings).await;
        }
        Err(e) => {
            // The session was admitted and then never served. Recorded as a
            // failed session instead of vanishing (AUDIT #347).
            tracing::warn!(
                request_id = %ctx.request_id,
                provider = %dep.provider.name,
                error = %e,
                "realtime upstream connection failed"
            );
            status = 502;
            stop_reason = "realtime_upstream_error";
        }
    }
    dep.decrement_inflight();

    // Unconditional: every session that passed admission gets a row,
    // including the ones with no usage to price. Bill BEFORE releasing the
    // deployment's estimated slot: `settle_tokens` resolves the rpm/tpm event
    // by `ctx.request_id`, so refunding first drops the event and lets a
    // successful session escape the deployment's rpm cap entirely (AUDIT #655).
    bill_realtime_session(&state, &info, &mut ctx, &dep, usage, status, stop_reason).await;
    dep.release_slot(&ctx.request_id);
    if status >= 400 {
        // Never served, so the reservation is phantom: refund it rather than
        // confirming a zero-token one (the HTTP path's release on a failed
        // request, same shape).
        state.limiter.release(&info.key_id, &ctx.request_id).await;
    } else {
        record_tpm_usage(&state, &info, &ctx).await;
    }
}

/// Build the upstream handshake request with the credentials the realtime
/// surface needs (`Authorization: Bearer …`, `OpenAI-Beta: realtime=v1`).
/// `ClientRequestBuilder` appends headers without hand-parsing them, and its
/// `IntoClientRequest` impl is what `connect_async*` consumes.
///
/// A URL that does not parse is a dial failure (a misconfigured base_url the
/// adapter handed back verbatim), recorded like any other: Python fails
/// loudly at dial time too, never by guessing a scheme.
fn build_upstream_request(
    url: &str,
    secret: &str,
) -> Result<
    tokio_tungstenite::tungstenite::ClientRequestBuilder,
    tokio_tungstenite::tungstenite::Error,
> {
    let uri: tokio_tungstenite::tungstenite::http::Uri = url.parse().map_err(|e| {
        tokio_tungstenite::tungstenite::Error::Url(
            tokio_tungstenite::tungstenite::error::UrlError::UnableToConnect(format!(
                "realtime URL does not parse: {e}"
            )),
        )
    })?;
    let builder = tokio_tungstenite::tungstenite::ClientRequestBuilder::new(uri)
        .with_header("Authorization", format!("Bearer {secret}"))
        .with_header("OpenAI-Beta", "realtime=v1");
    Ok(builder)
}

/// Port of `_realtime_relay`: pump frames both ways until either side closes
/// or `max_session_s` fires. Returns the session's peak `(prompt,
/// completion)` pair, or None.
///
/// Audio responses arrive as binary frames and pass through untouched; only
/// a text frame can carry a JSON usage event.
///
/// Structure: the Python runs the two directions as `asyncio.ensure_future`
/// tasks and cancels both on the cap; the port spawns them likewise, with
/// the peak shared behind a lock (Python's closure over the `peak` list).
async fn realtime_relay(
    client: WebSocket,
    upstream: tokio_tungstenite::WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    settings: &RealtimeSettings,
) -> Option<(i64, i64)> {
    let peak: Arc<parking_lot::Mutex<Option<(i64, i64)>>> = Arc::new(parking_lot::Mutex::new(None));
    let (client_sink, client_stream) = client.split();
    let (upstream_sink, upstream_stream) = upstream.split();

    // From the client to the upstream. A client disconnecting mid-session is
    // the normal end of a realtime call, not an error worth a stack trace.
    let from_client = async move {
        let mut client_stream = client_stream;
        let mut upstream_sink = upstream_sink;
        loop {
            match client_stream.next().await {
                Some(Ok(Message::Text(text))) => {
                    if upstream_sink
                        .send(TsMessage::Text(text.as_str().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(Ok(Message::Binary(bin))) => {
                    if upstream_sink.send(TsMessage::Binary(bin)).await.is_err() {
                        break;
                    }
                }
                // Pings are answered by axum automatically; a pong carries
                // no session data.
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
            }
        }
        // Close the other side so its direction ends too.
        let _ = futures::SinkExt::close(&mut upstream_sink).await;
    };

    // From the upstream to the client, remembering any usage a frame bears.
    let up_peak = peak.clone();
    let from_upstream = async move {
        let mut upstream_stream = upstream_stream;
        let mut client_sink = client_sink;
        loop {
            match upstream_stream.next().await {
                Some(Ok(TsMessage::Text(text))) => {
                    let s = text.as_str();
                    // Bill on the peak, never the sum. response.done and
                    // the preceding item-done events restate overlapping
                    // windows of the same conversation, and a resumed
                    // response restates its input, so summing inflates
                    // every multi-turn session.
                    if s.contains("\"usage\"") {
                        if let Some(got) = realtime_usage(s) {
                            let mut peak = up_peak.lock();
                            let beats = match *peak {
                                None => true,
                                Some(p) => got.0 + got.1 > p.0 + p.1,
                            };
                            if beats {
                                *peak = Some(got);
                            }
                        }
                    }
                    if client_sink.send(Message::Text(s.into())).await.is_err() {
                        break;
                    }
                }
                Some(Ok(TsMessage::Binary(bin))) => {
                    if client_sink.send(Message::Binary(bin)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(TsMessage::Ping(p))) => {
                    let _ = client_sink.send(Message::Ping(p)).await;
                }
                Some(Ok(TsMessage::Pong(p))) => {
                    let _ = client_sink.send(Message::Pong(p)).await;
                }
                Some(Ok(TsMessage::Close(_))) | None => break,
                // Raw frames never surface on read; a protocol error ends
                // the direction (the caller records it as a failed session).
                Some(Ok(TsMessage::Frame(_))) | Some(Err(_)) => break,
            }
        }
        let _ = futures::SinkExt::close(&mut client_sink).await;
    };

    let mut client_task = tokio::spawn(from_client);
    let mut upstream_task = tokio::spawn(from_upstream);

    // `asyncio.wait(FIRST_COMPLETED, timeout=max_session_s)`.
    let cap = settings.max_session_s;
    let timed_out = tokio::select! {
        _ = &mut client_task => false,
        _ = &mut upstream_task => false,
        () = tokio::time::sleep(Duration::from_secs_f64(cap.max(0.0))), if cap > 0.0 => true,
    };
    if timed_out {
        // `max_session_s` fired with both directions still live: the turn in
        // flight is cut mid-stream, and the usage event pricing it may be
        // trailing right behind. Give the upstream pump a short grace window
        // before cancelling, or a session cut at the cap bills real tokens
        // at $0 and leaves no row to reconcile (AUDIT #347). Only on the
        // timeout path — when a direction genuinely finished, there is
        // nothing to wait for and holding the session open would be a
        // behaviour change.
        let _ = tokio::time::timeout(Duration::from_secs_f64(RT_USAGE_GRACE_S), async {
            loop {
                if upstream_task.is_finished() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }
    // Cancel both pumps (Python: task.cancel() + gather(return_exceptions)).
    client_task.abort();
    upstream_task.abort();
    let _ = tokio::join!(&mut client_task, &mut upstream_task);
    let peak = *peak.lock();
    peak
}

/// Port of `_realtime_usage`: extract `(prompt, completion)` from a
/// usage-bearing session event.
///
/// Reads defensively: a frame that is not JSON, or that carries no `usage`
/// (or a non-object one, or non-integer counts), yields None instead of
/// raising. A malformed frame must never tear down a live audio session —
/// the relay's job is to carry bytes, and failing to bill one event
/// under-counts one turn, while raising drops the call.
pub fn realtime_usage(text: &str) -> Option<(i64, i64)> {
    let event: Value = serde_json::from_str(text).ok()?;
    let obj = event.as_object()?;
    // Python: `if not isinstance(usage, dict) and isinstance(response, dict):`
    // — a present-but-non-object top-level `usage` still falls back to
    // `response.usage`.
    let usage = obj.get("usage").and_then(Value::as_object).or_else(|| {
        obj.get("response")
            .and_then(Value::as_object)
            .and_then(|r| r.get("usage"))
            .and_then(Value::as_object)
    })?;
    let i = usage
        .get("input_tokens")
        .map(int_or_zero)
        .unwrap_or(Some(0))?;
    let o = usage
        .get("output_tokens")
        .map(int_or_zero)
        .unwrap_or(Some(0))?;
    Some((i, o))
}

/// Python's `int(x or 0)`: null/absent/empty-string → 0; a bool is an int in
/// Python; a float truncates; a numeric string parses; other types yield None.
fn int_or_zero(v: &Value) -> Option<i64> {
    match v {
        Value::Null => Some(0),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::Bool(b) => Some(*b as i64),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0)
            } else {
                t.parse::<i64>().ok()
            }
        }
        _ => None,
    }
}

/// Port of `_record_tpm_usage`: add actual token usage to the tpm sliding
/// windows after a session.
async fn record_tpm_usage(state: &AppState, info: &AuthInfo, ctx: &RequestContext) {
    if let Some(u) = &ctx.usage {
        state
            .limiter
            .record_tokens(
                &info.key_id,
                u.prompt_tokens + u.completion_tokens,
                &ctx.request_id,
            )
            .await;
    }
}

/// Port of `_bill_realtime_session`: price one realtime session and write
/// its single request-log row.
///
/// Billed on the *peak* usage the upstream reported, not the sum of its
/// events, and charged exactly once — at close. `usage` None (or a zero
/// pair) means the session produced no usage event at all: the handshake
/// failed or timed out, upstream answered 401/5xx, or `max_session_s` cut
/// the session before a `response.done`. Those sessions still get a row —
/// the missing usage is itself the thing an operator has to be able to see
/// (AUDIT #347).
#[allow(clippy::too_many_arguments)]
async fn bill_realtime_session(
    state: &AppState,
    info: &AuthInfo,
    ctx: &mut RequestContext,
    dep: &Arc<Deployment>,
    usage: Option<(i64, i64)>,
    status: u16,
    stop_reason: &str,
) {
    ctx.deployment = Some(dep.clone());
    ctx.status = status;
    ctx.stop_reason = Some(stop_reason.to_string());
    let (prompt_tokens, completion_tokens) = usage.unwrap_or((0, 0));
    if prompt_tokens <= 0 && completion_tokens <= 0 {
        // Nothing to price, but the session happened. The zero counts are
        // marked *estimated*: they are zero because nothing was reported,
        // not because the provider said zero, and a spend report must never
        // present the latter as fact (AUDIT #131).
        ctx.usage = Some(Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            estimated: true,
            ..Default::default()
        });
        REALTIME_USAGE_MISSING.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            request_id = %ctx.request_id,
            status = status,
            stop_reason = stop_reason,
            provider = %dep.provider.name,
            key_id = %info.key_id,
            model_group = %ctx.group.clone().unwrap_or_default(),
            "realtime session closed with no usage"
        );
        state
            .logs
            .log_request(wiwi_core::gateway::build_log_event(ctx));
        return;
    }
    let model_key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
    let priced = state.cost.read().cost_with_status(
        &model_key,
        prompt_tokens,
        completion_tokens,
        0,
        0,
        true,
        Some(dep.provider.provider_type.as_str()),
        Some(dep.provider.name.as_str()),
    );
    ctx.usage = Some(Usage {
        prompt_tokens,
        completion_tokens,
        ..Default::default()
    });
    dep.settle_tokens(&ctx.request_id, prompt_tokens + completion_tokens);
    ctx.cost = priced.cost;
    let auth = state.auth.read().await.clone();
    if let Some(auth) = auth {
        // Charge the virtual key for real tokens consumed. Use the
        // unconditional true-up, matching what `record_spend` applies for a
        // request that already crossed its cap: the upstream really served
        // these tokens, so the cap must not reject them; it only blocks
        // FUTURE requests (AUDIT #345).
        if auth
            .apply_spend_trueup(&info.key_id, priced.cost)
            .await
            .is_err()
        {
            // Loud, counted, and never swallowed silently (AUDIT #179/#345):
            // a realtime session that cannot be charged is money the budget
            // cap is not enforcing, and it must be visible in /health and
            // /metrics.
            state.spend_charge_failures.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                key_id = %info.key_id,
                cost = priced.cost,
                "realtime_spend_charge_failed"
            );
        }
    }
    state
        .logs
        .log_request(wiwi_core::gateway::build_log_event(ctx));
    tracing::info!(
        request_id = %ctx.request_id,
        status = status,
        stop_reason = stop_reason,
        model_group = %ctx.group.clone().unwrap_or_default(),
        provider = %dep.provider.name,
        key_id = %info.key_id,
        prompt_tokens = prompt_tokens,
        completion_tokens = completion_tokens,
        cost = priced.cost,
        "realtime_session_billed"
    );
}

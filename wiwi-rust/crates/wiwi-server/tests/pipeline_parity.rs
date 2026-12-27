//! Pipeline / middleware parity with `wiwi/server/app.py` and
//! `wiwi/server/dependencies.py`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use tower::ServiceExt;

use wiwi_auth::{sign_session, verify_session, CreateKeyParams, SESSION_TTL};
use wiwi_context::Surface;
use wiwi_server::app::{
    authenticate, bearer_token, create_app, require_admin, require_user, resolve_current_user,
    session_cookie,
};
use wiwi_server::state::AppState;

const MASTER_KEY: &str = "sk-master-pipeline-parity";

async fn live_state(tag: &str, extra_yaml: &str) -> Arc<AppState> {
    let path = std::env::temp_dir().join(format!(
        "wiwi-pipeline-parity-{tag}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let raw = format!(
        "providers:\n  - name: openai-main\n    provider: openai\n    base_url: http://127.0.0.1:9/v1\n    keys: [{{label: main, key: 'sk-upstream'}}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {{provider: openai-main, model: unlisted-upstream}}\ngeneral_settings:\n  master_key: '{MASTER_KEY}'\n  database_url: '{}'\nwiwi_settings:\n  max_request_body_mb: 1\n{extra_yaml}",
        path.to_string_lossy()
    );
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    state
}

async fn send(app: &axum::Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp: Response = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
        .await
        .expect("body collects");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[test]
fn bearer_token_scheme_case_whitespace_and_fallback() {
    let mut h = HeaderMap::new();
    h.insert(header::AUTHORIZATION, HeaderValue::from_static("  "));
    assert_eq!(bearer_token(&h), "");

    h.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("bEaReR  abc  "),
    );
    assert_eq!(bearer_token(&h), "abc");

    // Non-matching 7-byte prefix after "bearer" falls back without panicking.
    h.insert(
        header::AUTHORIZATION,
        HeaderValue::from_bytes(b"bearer\xc3\xa9xyz").unwrap(),
    );
    h.insert("x-api-key", HeaderValue::from_static("  key-two  "));
    assert_eq!(bearer_token(&h), "key-two");

    h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic zzz"));
    assert_eq!(bearer_token(&h), "key-two");

    h.remove("x-api-key");
    assert_eq!(bearer_token(&h), "");
}

#[tokio::test]
async fn guards_and_duplicate_cookie_resolution_match_python() {
    let state = live_state("guards", "").await;

    let empty = HeaderMap::new();
    let e = require_user(&state, &empty).await.unwrap_err();
    assert_eq!(
        (e.status, e.etype.as_str(), e.message.as_str()),
        (401, "authentication_error", "authentication required")
    );
    let e = require_admin(&state, &empty).await.unwrap_err();
    assert_eq!(
        (e.status, e.etype.as_str(), e.message.as_str()),
        (401, "authentication_error", "authentication required")
    );

    let mut master = HeaderMap::new();
    master.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-master-pipeline-parity"),
    );
    assert_eq!(require_admin(&state, &master).await.unwrap().id, "master");

    let users = state.users.read().await.clone().unwrap();
    let user = users
        .create_user("regular_user", "password-12345")
        .await
        .unwrap();
    let secret = users.session_secret().to_string();
    let tok = sign_session(
        &secret,
        &user.id,
        "user",
        wiwi_recovery::wall_clock() + SESSION_TTL,
    );
    let mut cookie_headers = HeaderMap::new();
    cookie_headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("wiwi_session={tok}")).unwrap(),
    );

    let actor = require_user(&state, &cookie_headers).await.unwrap();
    assert_eq!(actor.id, user.id);
    let e = require_admin(&state, &cookie_headers).await.unwrap_err();
    assert_eq!(
        (e.status, e.etype.as_str(), e.message.as_str()),
        (403, "permission_error", "admin role required")
    );

    // Disabled user is refused even with a valid signature.
    users.patch(&user.id, None, Some(true)).await.unwrap();
    assert!(resolve_current_user(&state, &cookie_headers)
        .await
        .is_none());
    users.patch(&user.id, None, Some(false)).await.unwrap();

    // Starlette cookies: last duplicate wins, including an explicit empty value.
    let now = wiwi_recovery::wall_clock();
    let master_tok = sign_session(&secret, "master", "admin", now + 3600.0);
    let mut dup = HeaderMap::new();
    dup.append(
        header::COOKIE,
        HeaderValue::from_static("wiwi_session=stale-value; other=1"),
    );
    dup.append(
        header::COOKIE,
        HeaderValue::from_str(&format!("wiwi_session=\"{master_tok}\"")).unwrap(),
    );
    assert_eq!(session_cookie(&dup), master_tok);
    assert_eq!(
        resolve_current_user(&state, &dup).await.unwrap().id,
        "master"
    );

    let mut emptied = dup.clone();
    emptied.append(header::COOKIE, HeaderValue::from_static("wiwi_session="));
    assert_eq!(session_cookie(&emptied), "");
    assert!(resolve_current_user(&state, &emptied).await.is_none());
}

#[tokio::test]
async fn request_id_headers_v1_rewrite_and_early_413_dialects() {
    let state = live_state("mw-headers", "").await;
    let app = create_app(state);

    // Ordinary non-chat JSON responses get middleware request-id + latency headers.
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(is_hex16(
        headers.get("x-wiwi-request-id").unwrap().to_str().unwrap()
    ));
    assert!(headers.get("x-wiwi-latency-ms").is_some());

    // Uppercase /V1 prefix is rewritten, not redirected or 404'd.
    let (st, headers, body) = send(
        &app,
        Request::builder()
            .uri("/V1/models")
            .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body={body}");
    assert!(headers.get("x-wiwi-request-id").is_some());

    for (path, mode) in [
        ("/v1/messages", "messages"),
        ("/V1/messages", "messages"),
        ("/v1/completions", "chat"),
        ("/v1/chat/completions", "chat"),
        ("/v1/responses", "responses"),
    ] {
        let (st, headers, body) = send(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header("content-type", "application/json")
                .header("content-length", "2097152")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{path}: {body}");
        let rid_hdr = headers.get("x-wiwi-request-id").unwrap().to_str().unwrap();
        assert!(is_hex16(rid_hdr));
        if mode == "messages" {
            assert_eq!(body["type"], "error");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert_eq!(body["request_id"], rid_hdr);
        } else {
            assert!(body.get("type").is_none());
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert_eq!(body["error"]["code"], "invalid_request_error");
            if mode == "responses" {
                assert!(body["error"].get("param").is_some());
            } else {
                assert!(
                    body["error"].get("param").is_none(),
                    "completions uses chat envelope: {body}"
                );
            }
        }
    }

    // Non-integer Content-Length is NOT refused by the early middleware guard.
    for cl in ["not-a-number", " 2097152", "+2097152"] {
        let (st, _, _) = send(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/auth/login")
                .header("content-type", "application/json")
                .header("content-length", cl)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_ne!(st, StatusCode::PAYLOAD_TOO_LARGE, "Content-Length {cl:?}");
    }

    // Unmatched /V1 API path still gets a JSON 404 (not SPA HTML), with request id.
    let (st, headers, body) = send(
        &app,
        Request::builder()
            .uri("/V1/definitely-not-a-route")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(headers.get("x-wiwi-request-id").is_some());
    assert!(body.is_object());

    // /admin/backup/import is exempt from the default cap.
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/backup/import")
            .header("content-type", "application/json")
            .header("content-length", "999999999")
            .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_ne!(st, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn streamed_and_non_object_bodies_use_dialect_json_body_errors() {
    let state = live_state("mw-streamed", "").await;
    let app = create_app(state);

    // No Content-Length header (chunked): streamed guard + json_body still 413.
    let big = "x".repeat(1024 * 1024 + 256);
    let payload = format!("{{\"model\":\"gpt-4o\",\"prompt\":\"{big}\"}}");
    let (st, headers, body) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/completions")
            .header("content-type", "application/json")
            .body(Body::from(payload))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(body["error"].get("param").is_none());
    assert!(headers.get("x-wiwi-request-id").is_some());

    // Non-object JSON body is 400 in the surface's envelope with request id.
    let (st, headers, body) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
            .body(Body::from("[1,2,3]"))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(
        body["request_id"],
        headers["x-wiwi-request-id"].to_str().unwrap()
    );
}

#[tokio::test]
async fn sliding_session_cookie_renewal_and_no_stacking() {
    let state = live_state("renewal", "").await;
    let users = state.users.read().await.clone().unwrap();
    let user = users
        .create_user("renew_user", "password-12345")
        .await
        .unwrap();
    let secret = users.session_secret().to_string();
    let now = wiwi_recovery::wall_clock();
    // Past half-life, still unexpired.
    let aging = sign_session(&secret, &user.id, "user", now + SESSION_TTL * 0.25);
    let fresh = sign_session(&secret, &user.id, "user", now + SESSION_TTL);

    let app = create_app(state);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/me")
                .header(header::COOKIE, format!("wiwi_session={aging}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let set_cookies: Vec<String> = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert_eq!(set_cookies.len(), 1, "{set_cookies:?}");
    let cookie_line = &set_cookies[0];
    assert!(cookie_line.contains("HttpOnly") && cookie_line.contains("Path=/"));
    let renewed = cookie_line
        .strip_prefix("wiwi_session=")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let (_, _, new_exp) = verify_session(&secret, renewed).expect("renewed token verifies");
    assert!(new_exp > now + SESSION_TTL * 0.9);

    // Fresh cookie is left alone.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .header(header::COOKIE, format!("wiwi_session={fresh}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.headers().get_all(header::SET_COOKIE).iter().count(), 0);

    // A response that already sets wiwi_session (logout clears it) never stacks a renewal.
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/auth/logout")
                .header(header::COOKIE, format!("wiwi_session={aging}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.headers().get_all(header::SET_COOKIE).iter().count(), 1);
}

#[tokio::test]
async fn authenticate_unpriced_reject_policy_and_budget_float_message() {
    let state = live_state("unpriced", "").await;
    // Turn on unpriced_model_policy=reject in general_settings.
    state
        .config
        .write()
        .await
        .general_settings
        .unpriced_model_policy = wiwi_config::models::UnpricedModelPolicy::Reject;

    // Model group `gpt-4o` maps to unlisted-upstream which has no pricing entry.
    assert!(state
        .cost
        .read()
        .resolve(
            "openai/unlisted-upstream",
            Some("openai"),
            Some("openai-main")
        )
        .is_none());

    let auth = state.auth.read().await.clone().unwrap();
    let (_kid, _plaintext) = auth
        .create_key(CreateKeyParams {
            alias: "budget-capped".into(),
            models: None,
            max_budget: Some(json!(10.0)),
            rpm: None,
            tpm: None,
            ttl_seconds: None,
            custom_key: Some("sk-budget-key-0123456789".into()),
            owner_id: None,
            priority: None,
        })
        .await
        .unwrap();

    let mut h = HeaderMap::new();
    h.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-budget-key-0123456789"),
    );
    let err = authenticate(&state, &h, "gpt-4o", Surface::Chat, None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 503);
    assert_eq!(err.etype, "unpriced_model_error");
    assert_eq!(
        err.message,
        "model 'gpt-4o' has no pricing entry; budget-capped keys are refused until an admin prices it (general_settings.unpriced_model_policy=reject)"
    );

    // Master keys have no budget cap and are not subject to unpriced rejection.
    let mut mh = HeaderMap::new();
    mh.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {MASTER_KEY}")).unwrap(),
    );
    assert!(authenticate(&state, &mh, "gpt-4o", Surface::Chat, None)
        .await
        .is_ok());

    // Spend up to the budget and check exact Python float formatting in the 402.
    let key_id = auth
        .authenticate("sk-budget-key-0123456789")
        .await
        .unwrap()
        .unwrap()
        .key_id;
    assert!(auth.update_spend(&key_id, 10.0).await.unwrap());
    let err = authenticate(&state, &h, "gpt-4o", Surface::Chat, None)
        .await
        .unwrap_err();
    assert_eq!(err.status, 402);
    assert_eq!(err.etype, "budget_exceeded");
    assert_eq!(err.message, "budget exhausted (10.0000/10.0)");
}

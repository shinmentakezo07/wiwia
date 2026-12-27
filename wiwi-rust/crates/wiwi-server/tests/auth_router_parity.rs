//! Parity tests for `routers/auth.rs` against `wiwi/server/routers/auth.py`.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;
use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

async fn live_app(tag: &str) -> Router {
    let path = std::env::temp_dir().join(format!(
        "wiwi-auth-parity-{tag}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let raw = format!(
        "providers:\n  - name: openai-main\n    provider: openai\n    base_url: http://127.0.0.1:9/v1\n    keys: [{{label: main, key: 'sk-test-auth-parity'}}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {{provider: openai-main, model: gpt-4o}}\ngeneral_settings:\n  master_key: 'sk-master-auth-parity'\n  database_url: '{}'\n",
        path.to_string_lossy()
    );
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    // Keep the SQLite file on disk: pool connections open it lazily.
    create_app(state)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    raw_body: Option<&str>,
    cookie: Option<&str>,
    ip: &str,
) -> (StatusCode, Vec<String>, Value) {
    let payload = match (body, raw_body) {
        (_, Some(raw)) => raw.as_bytes().to_vec(),
        (Some(v), None) => serde_json::to_vec(&v).unwrap(),
        (None, None) => Vec::new(),
    };
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(ConnectInfo(
            format!("{ip}:12345").parse::<SocketAddr>().unwrap(),
        ));
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
    }
    let req = builder.body(Body::from(payload)).unwrap();
    let resp = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let cookies = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, cookies, value)
}

fn session_pair(set_cookies: &[String]) -> String {
    let raw = set_cookies
        .iter()
        .find(|c| c.starts_with("wiwi_session="))
        .expect("session cookie set");
    raw.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn signup_login_me_logout_roundtrip() {
    let app = live_app("roundtrip").await;
    let ip = "127.0.10.1";

    let (st, cookies, body) = send(
        &app,
        "POST",
        "/auth/signup",
        Some(json!({"username": "Alice01", "password": "supersecret123"})),
        None,
        None,
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "signup body: {body}");
    assert_eq!(body["user"]["username"], "alice01");
    assert_eq!(body["user"]["role"], "user");
    let obj = body["user"].as_object().unwrap();
    let mut keys: Vec<&str> = obj.keys().map(|s| s.as_str()).collect();
    keys.sort();
    assert_eq!(keys, ["id", "role", "username"]);
    let session = session_pair(&cookies);
    let full_cookie = cookies
        .iter()
        .find(|c| c.starts_with("wiwi_session="))
        .unwrap();
    assert!(full_cookie.contains("HttpOnly"), "{full_cookie}");
    assert!(full_cookie.contains("SameSite=Lax"), "{full_cookie}");
    assert!(full_cookie.contains("Path=/"), "{full_cookie}");
    assert!(full_cookie.contains("Max-Age=604800"), "{full_cookie}");
    assert!(!full_cookie.contains("Secure"), "{full_cookie}");
    let uid = body["user"]["id"].as_str().unwrap().to_string();

    // Anonymous /me
    let (st, _, body) = send(&app, "GET", "/auth/me", None, None, None, ip).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, json!({"user": null}));

    // Logged-in /me
    let (st, _, body) = send(&app, "GET", "/auth/me", None, None, Some(&session), ip).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["user"]["id"], uid.as_str());
    assert_eq!(body["user"]["username"], "alice01");

    // Logout clears cookie
    let (st, cookies, body) =
        send(&app, "POST", "/auth/logout", None, None, Some(&session), ip).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, json!({"ok": true}));
    let cleared = cookies
        .iter()
        .find(|c| c.starts_with("wiwi_session="))
        .unwrap();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert!(cleared.contains("Path=/"), "{cleared}");

    // Login normalizes case and whitespace; wrong password is 401.
    let (st, _, body) = send(
        &app,
        "POST",
        "/auth/login",
        Some(json!({"username": "Alice01", "password": "wrong-password"})),
        None,
        None,
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["type"], "authentication_error");
    assert_eq!(body["error"]["message"], "invalid credentials");

    let (st, cookies, body) = send(
        &app,
        "POST",
        "/auth/login",
        Some(json!({"username": "  ALICE01 ", "password": "supersecret123"})),
        None,
        None,
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "login body: {body}");
    assert_eq!(body["user"]["id"], uid.as_str());
    let _ = session_pair(&cookies);
}

#[tokio::test]
async fn signup_validation_duplicate_and_json_errors() {
    let app = live_app("validation").await;

    // Non-string fields rejected before throttle consumption.
    for _ in 0..8 {
        let (st, _, body) = send(
            &app,
            "POST",
            "/auth/signup",
            Some(json!({"username": 123, "password": "supersecret123"})),
            None,
            None,
            "127.0.11.1",
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(
            body["error"]["message"],
            "username and password must be strings"
        );
    }

    let (st, _, body) = send(
        &app,
        "POST",
        "/auth/signup",
        Some(json!({"username": "validuser", "password": "short"})),
        None,
        None,
        "127.0.11.2",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["message"],
        "password must be at least 8 characters"
    );

    let (st, _, body) = send(
        &app,
        "POST",
        "/auth/signup",
        None,
        Some("{not-json"),
        None,
        "127.0.11.3",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["message"], "request body is not valid JSON");

    let (st, _, body) = send(
        &app,
        "POST",
        "/auth/signup",
        Some(json!([1, 2, 3])),
        None,
        None,
        "127.0.11.4",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["message"],
        "request body must be a JSON object"
    );

    let (st, _, _) = send(
        &app,
        "POST",
        "/auth/signup",
        Some(json!({"username": "dupuser", "password": "supersecret123"})),
        None,
        None,
        "127.0.11.5",
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Duplicate (even with different case) is a 409 conflict with exact message.
    let (st, _, body) = send(
        &app,
        "POST",
        "/auth/signup",
        Some(json!({"username": "DUPUSER", "password": "supersecret123"})),
        None,
        None,
        "127.0.11.5",
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["error"]["type"], "conflict");
    assert_eq!(body["error"]["message"], "username already taken");

    // Signup throttle: limit 5 consumed create attempts -> 6th create is 429.
    let mut saw_429 = false;
    for _ in 0..6 {
        let (st, _, body) = send(
            &app,
            "POST",
            "/auth/signup",
            Some(json!({"username": "bad name!", "password": "supersecret123"})),
            None,
            None,
            "127.0.11.6",
        )
        .await;
        if st == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(body["error"]["type"], "rate_limit_error");
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("too many signups from this address, retry in "));
            saw_429 = true;
        }
    }
    assert!(saw_429, "expected signup throttle 429 after 5 attempts");
}

#[tokio::test]
async fn login_throttle_master_key_and_non_string_username() {
    let app = live_app("throttle").await;
    let ip = "127.0.12.1";

    // 10 failed attempts consume the budget; the 11th is throttled with 429.
    for i in 0..10 {
        let (st, _, body) = send(
            &app,
            "POST",
            "/auth/login",
            Some(json!({"username": "bruteuser", "password": "wrong-password"})),
            None,
            None,
            ip,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "attempt {i}: {body}");
    }
    let (st, _, body) = send(
        &app,
        "POST",
        "/auth/login",
        Some(json!({"username": "BRUTEUSER", "password": "wrong-password"})),
        None,
        None,
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["type"], "rate_limit_error");
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(
        msg.starts_with("too many failed login attempts, retry in ") && msg.ends_with('s'),
        "unexpected retry message: {msg}"
    );

    // Different normalized username on the same IP has its own bucket.
    let (st, _, _) = send(
        &app,
        "POST",
        "/auth/login",
        Some(json!({"username": "otheruser", "password": "wrong-password"})),
        None,
        None,
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Non-string username returns 401 immediately without consuming a slot.
    for _ in 0..12 {
        let (st, _, body) = send(
            &app,
            "POST",
            "/auth/login",
            Some(json!({"username": 42, "password": "wrong-password"})),
            None,
            None,
            "127.0.12.2",
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["message"], "invalid credentials");
    }

    // Master key login -> synthetic admin + session cookie, and success resets budget.
    let mk_ip = "127.0.12.3";
    for _ in 0..3 {
        let (st, _, body) = send(
            &app,
            "POST",
            "/auth/login",
            Some(json!({"master_key": "wrong-master"})),
            None,
            None,
            mk_ip,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["message"], "invalid master key");
    }
    let (st, cookies, body) = send(
        &app,
        "POST",
        "/auth/login",
        Some(json!({"master_key": "sk-master-auth-parity"})),
        None,
        None,
        mk_ip,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "master login body: {body}");
    assert_eq!(
        body["user"],
        json!({"id": "master", "username": "master", "role": "admin"})
    );
    let mk_session = session_pair(&cookies);
    let (st, _, body) = send(
        &app,
        "GET",
        "/auth/me",
        None,
        None,
        Some(&mk_session),
        mk_ip,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["user"]["id"], "master");
}

#[tokio::test]
async fn playground_key_anonymous_401_and_reuse() {
    let app = live_app("pgkey").await;
    let ip = "127.0.13.1";

    let (st, _, body) = send(&app, "POST", "/auth/playground-key", None, None, None, ip).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["type"], "authentication_error");
    assert_eq!(body["error"]["message"], "authentication required");

    let (st, cookies, body) = send(
        &app,
        "POST",
        "/auth/signup",
        Some(json!({"username": "pguser", "password": "supersecret123"})),
        None,
        None,
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let session = session_pair(&cookies);

    let (st, _, first) = send(
        &app,
        "POST",
        "/auth/playground-key",
        None,
        None,
        Some(&session),
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "playground key body: {first}");
    let key = first["key"].as_str().expect("plaintext key").to_string();
    assert!(!key.is_empty());

    let (st, _, second) = send(
        &app,
        "POST",
        "/auth/playground-key",
        None,
        None,
        Some(&session),
        ip,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(second["key"], key);
}

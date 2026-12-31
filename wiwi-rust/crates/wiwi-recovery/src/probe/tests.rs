use super::*;

#[test]
fn verdicts() {
    assert_eq!(probe_verdict(Some(200), None, false), ProbeVerdict::Healthy);
    assert_eq!(
        probe_verdict(Some(429), None, false),
        ProbeVerdict::AliveThrottled
    );
    assert_eq!(
        probe_verdict(Some(401), None, false),
        ProbeVerdict::CredsRejected
    );
    assert_eq!(
        probe_verdict(Some(403), None, false),
        ProbeVerdict::CredsRejected
    );
    assert_eq!(
        probe_verdict(Some(400), None, false),
        ProbeVerdict::CredsValidModelBad
    );
    assert_eq!(
        probe_verdict(Some(404), None, false),
        ProbeVerdict::CredsValidModelBad
    );
    assert_eq!(
        probe_verdict(Some(500), None, false),
        ProbeVerdict::Unreachable
    );
    assert_eq!(probe_verdict(None, None, false), ProbeVerdict::Unreachable);
}

#[test]
fn envelope_detection() {
    // Bare {"code": 0} is not an error.
    assert!(!body_is_error_envelope(
        Some(br#"{"code": 0, "msg": "ok"}"#),
        false
    ));
    // Non-zero code envelope on 200 = dead session (AUDIT #96).
    assert!(body_is_error_envelope(
        Some(br#"{"code": 401, "msg": "expired"}"#),
        false
    ));
    // Anthropic/OpenAI dialect error bodies (AUDIT #269).
    assert!(body_is_error_envelope(
        Some(br#"{"type": "error", "error": {"type": "overloaded_error"}}"#),
        false
    ));
    assert!(body_is_error_envelope(
        Some(br#"{"error": {"message": "bad key", "type": "invalid"}}"#),
        false
    ));
    // A content body that merely carries an "error" key is NOT one.
    assert!(!body_is_error_envelope(Some(br#"{"error": null}"#), false));
    // SSE-wrapped envelope in a 200 body.
    let sse = b"data: {\"code\": 500, \"msg\": \"credits\"}\n\n";
    assert!(body_is_error_envelope(Some(sse), false));
    // Unframed single-line JSON envelope: it parses as a bare dict, so it
    // is an error in BOTH modes; allow_unframed only matters for
    // multi-line non-SSE bodies, which json.loads cannot parse whole.
    let unframed = b"{\"code\": 500, \"msg\": \"credits\"}";
    assert!(body_is_error_envelope(Some(unframed), false));
    assert!(body_is_error_envelope(Some(unframed), true));
    // A multi-line envelope body needs the unframed parser (round 194).
    let multi = b"{\"delta\": \"x\"}\n{\"code\": 401, \"msg\": \"expired\"}\n";
    assert!(body_is_error_envelope(Some(multi), true));
    assert!(!body_is_error_envelope(Some(multi), false));
    // A frame carrying U+2028 inside a JSON string is not torn (AUDIT #566).
    let evil = format!("data: {{\"code\": 500, \"msg\": \"a{}b\"}}\n\n", '\u{2028}');
    assert!(body_is_error_envelope(Some(evil.as_bytes()), false));
    assert!(!body_is_error_envelope(None, false));
}

#[test]
fn probe_request_shape() {
    let r = probe_request(false, "claude-4");
    assert_eq!(r.model, "claude-4");
    assert!(!r.stream);
    assert_eq!(r.gen_params.max_tokens, Some(1));
    assert!(matches!(r.messages[0].parts[0], wiwi_ir::Part::Text(_)));
}

use super::*;

#[test]
fn retry_after_matches_python_finite_clamp_and_dates() {
    assert_eq!(parse_retry_after(Some("nan")), None);
    assert_eq!(parse_retry_after(Some("inf")), None);
    assert_eq!(parse_retry_after(Some("-inf")), None);
    assert_eq!(parse_retry_after(Some("Infinity")), None);
    assert_eq!(parse_retry_after(Some("-5")), Some(0.0));
    assert_eq!(parse_retry_after(Some(" 2.5 ")), Some(2.5));
    assert_eq!(parse_retry_after(None), None);
    assert_eq!(parse_retry_after(Some("garbage")), None);
    // Past HTTP-date clamps to 0.
    assert_eq!(
        parse_retry_after(Some("Wed, 21 Oct 1992 07:28:00 GMT")),
        Some(0.0)
    );
    assert!(parse_retry_after(Some("Sun, 06 Nov 2094 08:49:37 GMT")).is_some());
}

#[test]
fn retry_after_parsing() {
    assert_eq!(parse_retry_after(Some("30")), Some(30.0));
    assert_eq!(parse_retry_after(Some(" 7.5 ")), Some(7.5));
    assert_eq!(parse_retry_after(Some("garbage")), None);
    assert_eq!(parse_retry_after(Some("")), None);
    assert_eq!(parse_retry_after(None), None);
    // An HTTP-date in the past clamps to 0.
    let past = chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2015 07:28:00 GMT")
        .unwrap()
        .to_rfc2822();
    assert_eq!(parse_retry_after(Some(&past)), Some(0.0));
}

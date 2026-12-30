//! Port of tests/test_fix_round216.py — back-to-back unframed lines behind
//! a framed event all survive (SSE parser pending-event queue).

use wiwi_streaming::LineSSEParser;

#[test]
fn test_consecutive_unframed_lines_after_framed_event_all_survive() {
    let mut parser = LineSSEParser::new(true);
    assert!(parser.feed_line("data: {\"a\":1}").is_none());
    assert_eq!(parser.feed_line("{\"b\":2}").unwrap().data, "{\"a\":1}");
    assert_eq!(parser.feed_line("{\"c\":3}").unwrap().data, "{\"b\":2}");
    assert_eq!(parser.feed_line("{\"d\":4}").unwrap().data, "{\"c\":3}");
    let evt = parser.flush().unwrap();
    assert_eq!(evt.data, "{\"d\":4}");
    assert!(parser.flush().is_none());
}

#[test]
fn test_unframed_run_then_framed_event_keeps_order() {
    let mut parser = LineSSEParser::new(true);
    let mut out: Vec<String> = Vec::new();
    for line in [
        "data: {\"s\":1}",
        "{\"s\":2}",
        "{\"s\":3}",
        "data: {\"s\":4}",
        "",
    ] {
        if let Some(evt) = parser.feed_line(line) {
            out.push(evt.data);
        }
    }
    if let Some(evt) = parser.flush() {
        out.push(evt.data);
    }
    assert_eq!(
        out,
        vec![
            "{\"s\":1}".to_string(),
            "{\"s\":2}".to_string(),
            "{\"s\":3}".to_string(),
            "{\"s\":4}".to_string(),
        ]
    );
}

use super::*;
use crate::deltas::*;

fn start() -> IRStreamDelta {
    IRStreamDelta::StreamStart(StreamStart {
        model: "m".into(),
        ..Default::default()
    })
}

#[test]
fn legal_stream_passes() {
    let deltas = vec![
        start(),
        IRStreamDelta::TextDelta(TextDelta { text: "hi".into() }),
        IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 0,
            id: "c1".into(),
            name: "f".into(),
            builtin: None,
            block_type: Default::default(),
        }),
        IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 0,
            args_fragment: "{\"a\"".into(),
        }),
        IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }),
        IRStreamDelta::UsageFinal(UsageFinal::default()),
        IRStreamDelta::Finish(Finish::default()),
        IRStreamDelta::StreamEnd,
    ];
    assert_eq!(validate_stream(&deltas), None);
}

#[test]
fn parallel_siblings_legal_any_close_order() {
    let deltas = vec![
        start(),
        IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 0,
            id: "c1".into(),
            name: "f".into(),
            builtin: None,
            block_type: Default::default(),
        }),
        IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 1,
            id: "c2".into(),
            name: "g".into(),
            builtin: None,
            block_type: Default::default(),
        }),
        // Close out of order.
        IRStreamDelta::ToolCallClose(ToolCallClose { index: 1 }),
        IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }),
        IRStreamDelta::Finish(Finish::default()),
        IRStreamDelta::StreamEnd,
    ];
    assert_eq!(validate_stream(&deltas), None);
}

#[test]
fn repeated_usage_legal() {
    let deltas = vec![
        start(),
        IRStreamDelta::UsageFinal(UsageFinal::default()),
        IRStreamDelta::TextDelta(TextDelta { text: "x".into() }),
        IRStreamDelta::UsageFinal(UsageFinal::default()),
        IRStreamDelta::Finish(Finish::default()),
        IRStreamDelta::StreamEnd,
    ];
    assert_eq!(validate_stream(&deltas), None);
}

#[test]
fn violations_reported() {
    // Delta before StreamStart.
    let bad = vec![IRStreamDelta::TextDelta(TextDelta { text: "x".into() })];
    assert!(validate_stream(&bad)
        .unwrap()
        .contains("before StreamStart"));

    // ArgsDelta for a closed tool.
    let bad = vec![
        start(),
        IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 3,
            args_fragment: "{".into(),
        }),
    ];
    assert!(validate_stream(&bad)
        .unwrap()
        .contains("closed tool index 3"));

    // StreamEnd without Finish.
    let bad = vec![start(), IRStreamDelta::StreamEnd];
    assert!(validate_stream(&bad)
        .unwrap()
        .contains("StreamEnd without Finish"));

    // Truncated stream.
    let bad = vec![start()];
    assert!(validate_stream(&bad).unwrap().contains("no StreamEnd"));
}

#[test]
fn stream_error_legal_from_any_phase() {
    let mk_err = || {
        IRStreamDelta::StreamError(StreamError {
            message: "boom".into(),
            ..Default::default()
        })
    };
    let deltas = vec![start(), mk_err()];
    assert_eq!(validate_stream(&deltas), None);
    // Even without a Finish.
    let deltas = vec![
        start(),
        IRStreamDelta::TextDelta(TextDelta { text: "x".into() }),
        mk_err(),
    ];
    assert_eq!(validate_stream(&deltas), None);
}

#[test]
fn stream_error_after_terminal_is_a_violation() {
    let mk_err = || {
        IRStreamDelta::StreamError(StreamError {
            message: "late".into(),
            ..Default::default()
        })
    };
    let after_end = vec![
        start(),
        IRStreamDelta::Finish(Finish::default()),
        IRStreamDelta::StreamEnd,
        mk_err(),
    ];
    assert!(validate_stream(&after_end)
        .unwrap()
        .contains("already ended"));
    let twice = vec![start(), mk_err(), mk_err()];
    assert!(validate_stream(&twice).unwrap().contains("already ended"));
}

#[test]
fn encoder_explain() {
    let s = explain_encoder(Some("item_1"), &[3, 1], 2, 40, 5, true);
    assert!(s.contains("open=item_1"));
    assert!(s.contains("open_tools=[1, 3]"));
    assert!(s.contains("deferred=2item/40ch"));
    assert!(s.contains("usage=buffered"));
}

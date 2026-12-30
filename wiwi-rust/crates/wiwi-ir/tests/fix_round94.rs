//! Round 94 (IR half) — the shared predicate governing tool_call stop reasons
//! (AUDIT #271 and siblings). Wire encoder, streaming validation, resume-tape
//! and Gemini adapter invariants from this Python round belong to wiwi-wire,
//! wiwi-streaming and wiwi-providers respectively.

use wiwi_ir::translation::tool_call_finish_is_valid;

#[test]
fn predicate_only_governs_tool_call() {
    for reason in [
        "stop",
        "length",
        "content_filter",
        "pause_turn",
        "stop_sequence",
        "context_window_exceeded",
        "compaction",
    ] {
        assert!(tool_call_finish_is_valid(reason, 0, 0), "{reason}");
    }
}

#[test]
fn predicate_requires_a_call_behind_tool_call() {
    assert!(!tool_call_finish_is_valid("tool_call", 0, 0));
    assert!(tool_call_finish_is_valid("tool_call", 1, 0));
    assert!(tool_call_finish_is_valid("tool_call", 0, 1));
    assert!(tool_call_finish_is_valid("tool_call", 2, 3));
}

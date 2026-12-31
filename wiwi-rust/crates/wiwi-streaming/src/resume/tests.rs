use super::*;
use crate::deltas::{
    Finish, StreamStart, TextDelta, ThinkingDelta, ToolCallArgsDelta, ToolCallClose, ToolCallOpen,
};
use wiwi_ir::StopReason;

fn text(s: &str) -> IRStreamDelta {
    IRStreamDelta::TextDelta(TextDelta { text: s.into() })
}

fn thinking(s: &str) -> IRStreamDelta {
    IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: s.into(),
        ..Default::default()
    })
}

fn tool_open(index: i64, id: &str, name: &str) -> IRStreamDelta {
    IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: None,
        block_type: Default::default(),
    })
}

fn user_msg(s: &str) -> Message {
    Message {
        role: Role::User,
        parts: vec![Part::Text(TextPart {
            text: s.into(),
            cache_control: None,
        })],
    }
}

fn asst_text_of(m: &Message) -> String {
    m.parts
        .iter()
        .filter_map(|p| match p {
            Part::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect()
}

// -- TestStreamTape (test_streaming_improvements.py) --------------------

#[test]
fn append_and_replay() {
    let mut tape = StreamTape::default();
    tape.append(text("hello "));
    tape.append(text("world"));
    tape.append(IRStreamDelta::StreamEnd);
    let replayed = tape.replay(0);
    assert_eq!(replayed.len(), 2); // StreamEnd not stored
    assert!(replayed
        .iter()
        .all(|d| matches!(d, IRStreamDelta::TextDelta(_))));
}

#[test]
fn replay_text() {
    let mut tape = StreamTape::default();
    tape.append(text("hello "));
    tape.append(text("world"));
    assert_eq!(tape.replay_text(), "hello world");
}

#[test]
fn replay_thinking() {
    let mut tape = StreamTape::default();
    tape.append(thinking("thinking..."));
    tape.append(text("text"));
    assert_eq!(tape.replay_thinking(), "thinking...");
}

#[test]
fn skip_control_deltas() {
    let mut tape = StreamTape::default();
    tape.append(IRStreamDelta::StreamStart(StreamStart {
        model: "gpt-4".into(),
        ..Default::default()
    }));
    tape.append(IRStreamDelta::StreamEnd);
    assert!(tape.replay(0).is_empty());
    assert_eq!(tape.replay_text(), "");
}

#[test]
fn eviction() {
    // When max_bytes is exceeded, oldest entries are evicted.
    let mut tape = StreamTape::new(20);
    tape.append(text("0123456789")); // 10 bytes, seq 1
    tape.append(text("0123456789")); // 10 bytes, seq 2, total 20
    tape.append(text("X")); // 1 byte, total 21 > 20: evict first
    let replayed = tape.replay(0);
    // First entry evicted, second and third remain.
    let texts: Vec<&str> = replayed
        .iter()
        .filter_map(|d| match d {
            IRStreamDelta::TextDelta(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["0123456789", "X"]);
}

#[test]
fn seq_increments() {
    let mut tape = StreamTape::default();
    assert_eq!(tape.seq(), 0);
    tape.append(text("a"));
    assert_eq!(tape.seq(), 1);
    tape.append(text("b"));
    assert_eq!(tape.seq(), 2);
}

#[test]
fn replay_from_seq() {
    let mut tape = StreamTape::default();
    tape.append(text("a")); // seq 1
    tape.append(text("b")); // seq 2
    tape.append(text("c")); // seq 3
    let replayed = tape.replay(1);
    // seq > 1: entries with seq 2 and 3.
    assert_eq!(replayed.len(), 2);
    assert!(matches!(&replayed[0], IRStreamDelta::TextDelta(t) if t.text == "b"));
    assert!(matches!(&replayed[1], IRStreamDelta::TextDelta(t) if t.text == "c"));
}

#[test]
fn clear() {
    let mut tape = StreamTape::default();
    tape.append(text("hello"));
    tape.clear();
    assert!(tape.replay(0).is_empty());
    assert_eq!(tape.bytes(), 0);
}

// -- head_evicted (#68) and the never-evict-last rule (#483) ------------

#[test]
fn head_evicted_detected_when_replay_starts_past_evicted_range() {
    // Small tape: the two big text deltas evict everything appended
    // before them, and the first of the two evicts the second's own
    // predecessor — so by the end the tape head starts well past seq 2.
    let mut tape = StreamTape::new(96);
    tape.append(IRStreamDelta::StreamStart(StreamStart {
        model: "m".into(),
        ..Default::default()
    }));
    let seq1 = tape.append(text("keep")); // seq 1, evicted by the big ones
    tape.append(text(&"y".repeat(4096))); // evicted
    tape.append(text(&"z".repeat(4096))); // evicted
    tape.append(tool_open(0, "c0", "f0"));
    tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index: 0,
        args_fragment: r#"{"a":1}"#.into(),
    }));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    tape.append(IRStreamDelta::Finish(Finish {
        stop_reason: Some(StopReason::ToolCall),
        stop_sequence: None,
    }));
    tape.append(IRStreamDelta::StreamEnd);
    // Replaying from seq1: the first surviving entry is NOT seq1+1, so
    // the continuation's head (everything the client saw up to seq1) is
    // gone.
    assert_eq!(seq1, 1);
    assert!(tape.head_evicted(seq1));
}

#[test]
fn head_evicted_false_when_contiguous() {
    let mut tape = StreamTape::new(1 << 20); // no eviction
    let seq1 = tape.append(text("hi"));
    let seq2 = tape.append(text("there"));
    tape.append(IRStreamDelta::StreamEnd);
    assert!(!tape.head_evicted(seq1));
    assert!(!tape.head_evicted(seq2));
    // replay from beyond the tape (nothing left) is not a gap — it's
    // empty.
    assert!(!tape.head_evicted(tape.seq()));
}

#[test]
fn an_oversized_single_entry_is_never_evicted_to_empty() {
    // AUDIT #483: a single delta larger than the whole budget must not
    // leave the tape claiming "nothing was ever emitted".
    let mut tape = StreamTape::new(8);
    tape.append(text(&"x".repeat(100)));
    assert_eq!(tape.replay_text(), "x".repeat(100));
    assert!(tape.bytes() > 0);
}

#[test]
fn a_tape_that_dropped_an_entry_still_proves_the_gap() {
    // head_evicted is the only signal that a continuation is partial.
    let mut tape = StreamTape::new(8);
    tape.append(text("aaa")); // seq 1, evicted by the next
    tape.append(text(&"b".repeat(100))); // seq 2, overshoots on its own
    assert!(
        tape.head_evicted(0),
        "the tape dropped seq 1 and must not claim the prefix is complete"
    );
    let replayed = tape.replay(0);
    assert_eq!(replayed.len(), 1);
    assert!(matches!(&replayed[0], IRStreamDelta::TextDelta(t) if t.text == "b".repeat(100)));
}

// -- builtin deltas: charged 0, still replayed ---------------------------

#[test]
fn builtin_tool_deltas_are_taped_but_free() {
    let mut tape = StreamTape::new(16);
    tape.append(IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index: 0,
        id: "c0".into(),
        name: "web_search".into(),
        builtin: Some("web_search".into()),
        block_type: Default::default(),
    }));
    tape.append(IRStreamDelta::ServerToolResultDelta(
        crate::deltas::ServerToolResultDelta {
            index: 0,
            block: serde_json::Map::new(),
            builtin: Some("web_search".into()),
        },
    ));
    assert_eq!(tape.bytes(), 0); // builtin deltas are free
    assert_eq!(tape.replay(0).len(), 2); // but still replayed verbatim
}

// -- TestBuildContinuationMessages ---------------------------------------

#[test]
fn appends_assistant_text() {
    let mut tape = StreamTape::default();
    tape.append(text("Hello, "));
    tape.append(text("world!"));
    let original = vec![user_msg("Hi")];
    let result = build_continuation_messages(&tape, &original);
    assert_eq!(result.len(), 3); // original + assistant + continuation prompt
    assert_eq!(result[1].role, Role::Assistant);
    assert_eq!(asst_text_of(&result[1]), "Hello, world!");
}

#[test]
fn includes_thinking() {
    let mut tape = StreamTape::default();
    tape.append(thinking("Let me think..."));
    tape.append(text("Answer"));
    let original = vec![user_msg("Q")];
    let result = build_continuation_messages(&tape, &original);
    let assistant = &result[1];
    assert!(assistant
        .parts
        .iter()
        .any(|p| matches!(p, Part::Thinking(_))));
}

#[test]
fn empty_tape_no_continuation() {
    let tape = StreamTape::default();
    let original = vec![user_msg("Hi")];
    let result = build_continuation_messages(&tape, &original);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].role, Role::User);
}

#[test]
fn includes_partial_tool_calls() {
    // Partial tool calls must be preserved on resume so the model does
    // not re-emit them (duplicating tool calls the client already saw).
    let mut tape = StreamTape::default();
    tape.append(text("partial"));
    tape.append(tool_open(0, "call_1", "search"));
    tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index: 0,
        args_fragment: r#"{"q":"#.into(),
    }));
    tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index: 0,
        args_fragment: r#""x"}"#.into(),
    }));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    let original = vec![user_msg("Q")];
    let result = build_continuation_messages(&tape, &original);
    let assistant = &result[1];
    let tool_parts: Vec<&ToolUsePart> = assistant
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolUse(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(tool_parts.len(), 1);
    assert_eq!(tool_parts[0].id, "call_1");
    assert_eq!(tool_parts[0].name, "search");
    assert_eq!(tool_parts[0].args.get("q"), Some(&serde_json::json!("x")));
}

#[test]
fn truncated_tool_args_repaired() {
    // Truncated tool-call args (stream died mid-args) are auto-repaired.
    let mut tape = StreamTape::default();
    tape.append(tool_open(0, "call_1", "write"));
    tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index: 0,
        args_fragment: r#"{"path": "/tmp/f"#.into(),
    }));
    let original = vec![user_msg("Q")];
    let result = build_continuation_messages(&tape, &original);
    let tool_parts: Vec<&ToolUsePart> = result[1]
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolUse(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(tool_parts.len(), 1);
    assert_eq!(tool_parts[0].name, "write");
    // Truncated JSON was auto-repaired (unterminated string closed).
    assert_eq!(
        tool_parts[0].args.get("path"),
        Some(&serde_json::json!("/tmp/f"))
    );
}

#[test]
fn parallel_tool_calls_preserved() {
    // Parallel tool calls in the tape are all reconstructed in order.
    let mut tape = StreamTape::default();
    tape.append(tool_open(0, "c0", "get"));
    tape.append(tool_open(1, "c1", "set"));
    tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index: 0,
        args_fragment: r#"{"a":1}"#.into(),
    }));
    tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index: 1,
        args_fragment: r#"{"b":2}"#.into(),
    }));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 1 }));
    let original = vec![user_msg("Q")];
    let result = build_continuation_messages(&tape, &original);
    let tool_parts: Vec<&ToolUsePart> = result[1]
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolUse(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(tool_parts.len(), 2);
    assert_eq!(tool_parts[0].name, "get");
    assert_eq!(tool_parts[0].args.get("a"), Some(&serde_json::json!(1)));
    assert_eq!(tool_parts[1].name, "set");
    assert_eq!(tool_parts[1].args.get("b"), Some(&serde_json::json!(2)));
}

#[test]
fn builtin_calls_are_dropped_from_the_continuation_but_answered() {
    // Only client-dispatched calls are replayed; provider-hosted ones are
    // dropped from the continuation (their results came from the
    // provider that just died).
    let mut tape = StreamTape::default();
    tape.append(text("partial"));
    tape.append(IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index: 0,
        id: "c0".into(),
        name: "web_search".into(),
        builtin: Some("web_search".into()),
        block_type: Default::default(),
    }));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    let original = vec![user_msg("Q")];
    let result = build_continuation_messages(&tape, &original);
    let assistant = &result[1];
    assert!(!assistant
        .parts
        .iter()
        .any(|p| matches!(p, Part::ToolUse(t) if t.builtin.is_some())));
    // The synthesized follow-up carries the continuation prompt.
    let follow_up = &result[2];
    assert_eq!(follow_up.role, Role::User);
    assert_eq!(asst_text_of(follow_up), "Continue from where you left off.");
}

#[test]
fn client_tool_calls_get_placeholder_results() {
    // AUDIT #107: the continuation user turn must answer every tool_use.
    let mut tape = StreamTape::default();
    tape.append(text("partial"));
    tape.append(tool_open(0, "call_1", "search"));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    let original = vec![user_msg("Q")];
    let result = build_continuation_messages(&tape, &original);
    let follow_up = &result[2];
    let results: Vec<&ToolResultPart> = follow_up
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolResult(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_use_id, "call_1");
    assert_eq!(results[0].content, "(continuing)");
}

// -- fold_thinking_parts (AUDIT #118) -------------------------------------

#[test]
fn fold_signed_blocks_do_not_fuse() {
    let deltas = vec![
        thinking("block one"),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            signature: Some("sig1".into()),
            ..Default::default()
        }),
        thinking("block two"),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            signature: Some("sig2".into()),
            ..Default::default()
        }),
    ];
    let parts = fold_thinking_parts(&deltas);
    assert_eq!(parts.len(), 2, "two signed blocks must not fuse");
    assert_eq!(parts[0].text, "block one");
    assert_eq!(parts[0].signature.as_deref(), Some("sig1"));
    assert_eq!(parts[1].text, "block two");
    assert_eq!(parts[1].signature.as_deref(), Some("sig2"));
}

#[test]
fn fold_redacted_thinking_is_its_own_block() {
    let deltas = vec![
        thinking("before"),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            block_type: Some("redacted_thinking".into()),
            data: Some("blob".into()),
            ..Default::default()
        }),
        thinking("after"),
    ];
    let parts = fold_thinking_parts(&deltas);
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0].text, "before");
    assert!(matches!(
        parts[1].block_type,
        ThinkingBlockType::RedactedThinking
    ));
    assert_eq!(parts[1].data.as_deref(), Some("blob"));
    assert_eq!(parts[2].text, "after");
}

#[test]
fn fold_content_ends_the_run() {
    let deltas = vec![thinking("a"), text("hi"), thinking("b")];
    let parts = fold_thinking_parts(&deltas);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].text, "a");
    assert_eq!(parts[1].text, "b");
}

#[test]
fn fold_preserves_encrypted_content() {
    let deltas = vec![IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: "plan".into(),
        encrypted_content: Some("BLOB".into()),
        ..Default::default()
    })];
    let parts = fold_thinking_parts(&deltas);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text, "plan");
    assert_eq!(parts[0].encrypted_content.as_deref(), Some("BLOB"));

    // A blob-only run is still a part — dropping it loses the replay token.
    let blob_only = vec![IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: String::new(),
        encrypted_content: Some("BLOB2".into()),
        ..Default::default()
    })];
    let parts = fold_thinking_parts(&blob_only);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text, "");
    assert_eq!(parts[0].encrypted_content.as_deref(), Some("BLOB2"));
}

#[test]
fn empty_signature_neither_signs_nor_flushes_thinking_run() {
    let deltas = vec![
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: "a".into(),
            signature: Some(String::new()),
            ..Default::default()
        }),
        thinking("b"),
    ];
    let parts = fold_thinking_parts(&deltas);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text, "ab");
    assert_eq!(parts[0].signature, None);

    // A later non-empty signature still closes and signs the run.
    let signed = vec![
        deltas[0].clone(),
        thinking("b"),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            signature: Some("sig".into()),
            ..Default::default()
        }),
        thinking("c"),
    ];
    let parts = fold_thinking_parts(&signed);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].text, "ab");
    assert_eq!(parts[0].signature.as_deref(), Some("sig"));
    assert_eq!(parts[1].text, "c");
    assert_eq!(parts[1].signature, None);
}

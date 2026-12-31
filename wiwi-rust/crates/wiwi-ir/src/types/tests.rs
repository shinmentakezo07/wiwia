use super::*;
use serde_json::Value;

#[test]
fn stop_reason_roundtrip() {
    for s in [
        "stop",
        "length",
        "tool_call",
        "content_filter",
        "pause_turn",
        "stop_sequence",
        "context_window_exceeded",
        "compaction",
    ] {
        assert_eq!(StopReason::parse(s).as_str(), s);
    }
    assert_eq!(StopReason::parse("junk"), StopReason::Stop);
}

#[test]
fn stop_reason_serde_uses_ir_spellings() {
    for s in [
        "stop",
        "length",
        "tool_call",
        "content_filter",
        "pause_turn",
        "stop_sequence",
        "context_window_exceeded",
        "compaction",
    ] {
        let parsed: StopReason =
            serde_json::from_value(serde_json::json!(s)).expect("known spelling deserializes");
        assert_eq!(parsed.as_str(), s);
        assert_eq!(serde_json::to_value(parsed).unwrap(), serde_json::json!(s));
    }
}

#[test]
fn effort_budget_ladder() {
    assert_eq!(effort_to_thinking_budget("none"), None);
    assert_eq!(effort_to_thinking_budget("minimal"), Some(1024));
    assert_eq!(effort_to_thinking_budget("low"), Some(1024));
    assert_eq!(effort_to_thinking_budget("medium"), Some(8000));
    assert_eq!(effort_to_thinking_budget("high"), Some(32000));
    assert_eq!(effort_to_thinking_budget("xhigh"), Some(64000));
    assert_eq!(effort_to_thinking_budget("max"), Some(64000));
    assert_eq!(effort_to_thinking_budget("hight"), None);
}

#[test]
fn budget_to_effort_ladder() {
    assert_eq!(thinking_budget_to_effort(0), "none");
    assert_eq!(thinking_budget_to_effort(-5), "none");
    assert_eq!(thinking_budget_to_effort(2048), "low");
    assert_eq!(thinking_budget_to_effort(8000), "medium");
    assert_eq!(thinking_budget_to_effort(32000), "high");
    assert_eq!(thinking_budget_to_effort(64000), "xhigh");
}

#[test]
fn effective_effort_precedence() {
    assert_eq!(GenParams::default().effective_reasoning_effort(), None);
    assert_eq!(
        GenParams {
            thinking_type: Some("disabled".to_string()),
            ..GenParams::default()
        }
        .effective_reasoning_effort()
        .as_deref(),
        Some("none")
    );
    // An explicit reasoning_effort outranks "disabled".
    assert_eq!(
        GenParams {
            reasoning_effort: Some("high".to_string()),
            thinking_type: Some("disabled".to_string()),
            ..GenParams::default()
        }
        .effective_reasoning_effort()
        .as_deref(),
        Some("high")
    );
    assert_eq!(
        GenParams {
            effort: Some("low".to_string()),
            ..GenParams::default()
        }
        .effective_reasoning_effort()
        .as_deref(),
        Some("low")
    );
    assert_eq!(
        GenParams {
            thinking_budget: Some(32000),
            ..GenParams::default()
        }
        .effective_reasoning_effort()
        .as_deref(),
        Some("high")
    );
    assert_eq!(
        GenParams {
            thinking_type: Some("enabled".to_string()),
            ..GenParams::default()
        }
        .effective_reasoning_effort()
        .as_deref(),
        Some("medium")
    );
    assert_eq!(
        GenParams {
            thinking_type: Some("adaptive".to_string()),
            ..GenParams::default()
        }
        .effective_reasoning_effort(),
        None
    );
}

#[test]
fn effective_budget_off_switches_outrank() {
    assert_eq!(
        GenParams {
            thinking_budget: Some(32000),
            thinking_type: Some("disabled".to_string()),
            ..GenParams::default()
        }
        .effective_thinking_budget(),
        None
    );
    assert_eq!(
        GenParams {
            thinking_budget: Some(32000),
            reasoning_effort: Some("none".to_string()),
            ..GenParams::default()
        }
        .effective_thinking_budget(),
        None
    );
    assert_eq!(
        GenParams {
            thinking_budget: Some(32000),
            ..GenParams::default()
        }
        .effective_thinking_budget(),
        Some(32000)
    );
    assert_eq!(
        GenParams {
            thinking_type: Some("enabled".to_string()),
            ..GenParams::default()
        }
        .effective_thinking_budget(),
        Some(8000)
    );
}

#[test]
fn tool_result_block_type_normalizes() {
    let mut tr = ToolResultPart::new("t1", "ok");
    tr.block_type = "web_search_tool_result".to_string();
    tr.normalize_block_type();
    assert_eq!(tr.block_type, "web_search_tool_result");
    tr.block_type = "junk".to_string();
    tr.normalize_block_type();
    assert_eq!(tr.block_type, "tool_result");
}

#[test]
fn coerce_int_rejects_malformed() {
    assert_eq!(coerce_int(&serde_json::json!(true)), None);
    assert_eq!(coerce_int(&serde_json::json!("5")), None);
    assert_eq!(coerce_int(&serde_json::json!({"a": 1})), None);
    assert_eq!(coerce_int(&serde_json::json!(5)), Some(5));
    assert_eq!(coerce_int(&serde_json::json!(8000.0)), Some(8000));
    assert_eq!(coerce_int(&serde_json::json!(7.5)), None);
}

#[test]
fn part_text_of_borrows_the_text_views() {
    let text = Part::Text(TextPart {
        text: "hello".to_string(),
        ..Default::default()
    });
    assert_eq!(text.text_of(), "hello");
    assert_eq!(
        Part::ToolResult(ToolResultPart::new("t", "ok")).text_of(),
        "ok"
    );
    let thinking = Part::Thinking(ThinkingPart {
        text: "thought".to_string(),
        ..Default::default()
    });
    assert_eq!(thinking.text_of(), "thought");
    assert_eq!(Part::Image(ImagePart::default()).text_of(), "");
    assert_eq!(Part::Audio(AudioPart::default()).text_of(), "");
}

/// The four hand-written `Default` impls must match Python's dataclass
/// defaults. The derive would give `""` for each mime and `{}` for the
/// tool schema, which a wire encoder renders verbatim into an upstream
/// body the provider rejects. Python's values, for reference:
/// `ImagePart.mime="image/png"`, `AudioPart.mime="audio/wav"`,
/// `DocumentPart.mime="application/pdf"`, `Tool.parameters_json_schema=
/// {"type": "object"}`.
#[test]
fn defaults_match_python_dataclass_defaults() {
    let image = ImagePart::default();
    assert_eq!(image.mime, "image/png");
    assert_eq!(image.url, None);
    assert_eq!(image.b64, None);
    assert_eq!(image.file_id, None);
    assert!(image.cache_control.is_none());

    let audio = AudioPart::default();
    assert_eq!(audio.mime, "audio/wav");
    assert_eq!(audio.b64, None);

    let document = DocumentPart::default();
    assert_eq!(document.mime, "application/pdf");
    assert_eq!(document.name, None);
    assert_eq!(document.context, None);

    let tool = Tool::default();
    assert_eq!(
        tool.parameters_json_schema.get("type"),
        Some(&Value::String("object".to_string())),
        "Python defaults the schema to {{\"type\": \"object\"}}, not an empty map"
    );
    assert_eq!(tool.parameters_json_schema.len(), 1);
    assert_eq!(tool.name, "");
    assert_eq!(tool.description, "");
    assert!(tool.strict.is_none());
    assert!(tool.builtin.is_none());
}

/// `::new()` and `::default()` must not diverge — `new()` forwards to
/// `Default::default()` through struct update syntax, so a future edit to
/// one alone would silently split the two.
#[test]
fn constructors_agree_with_default() {
    assert_eq!(ImagePart::new().mime, ImagePart::default().mime);
    assert_eq!(AudioPart::new().mime, AudioPart::default().mime);
    assert_eq!(DocumentPart::new().mime, DocumentPart::default().mime);
    let via_new = Tool::new("t", "d");
    let via_default = Tool {
        name: "t".to_string(),
        description: "d".to_string(),
        ..Tool::default()
    };
    assert_eq!(
        via_new.parameters_json_schema,
        via_default.parameters_json_schema
    );
}

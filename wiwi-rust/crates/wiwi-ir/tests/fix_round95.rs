//! Round 95 (IR half) — the shared OpenAI finish-reason map accepts the
//! non-standard spellings OpenAI-compatible servers emit (AUDIT #270).
//! NIM/OpenRouter/Gemini/Anthropic adapter decode paths from this round
//! belong to wiwi-providers.

use serde_json::json;
use wiwi_ir::translation::normalize_finish_reason;
use wiwi_ir::StopReason;

#[test]
fn shared_map_accepts_the_nonstandard_spellings() {
    let spellings = [
        ("tool_use", StopReason::ToolCall),
        ("function_call", StopReason::ToolCall),
        ("max_tokens", StopReason::Length),
        ("end_turn", StopReason::Stop),
        ("error", StopReason::Stop),
        ("stop", StopReason::Stop),
        ("length", StopReason::Length),
        ("tool_calls", StopReason::ToolCall),
        ("content_filter", StopReason::ContentFilter),
    ];
    for (spelling, expected) in spellings {
        assert_eq!(
            normalize_finish_reason(&json!(spelling)),
            expected,
            "{spelling}"
        );
    }
}

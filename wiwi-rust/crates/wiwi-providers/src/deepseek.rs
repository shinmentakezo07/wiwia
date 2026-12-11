//! Port of `wiwi/providers/deepseek.py` — DeepSeek thinking-mode request
//! quirks shared by every adapter that fronts a DeepSeek model.
//!
//! Two rules: when a request carries `tools`, every history assistant message
//! must carry `reasoning_content` (presence is what the API validates), and
//! disabling thinking is `{"thinking": {"type": "disabled"}}` rather than
//! `reasoning_effort: "none"`.

use serde_json::{json, Map, Value};

use wiwi_ir as ir;

/// True for DeepSeek models — a case-insensitive substring match (ids arrive
/// both bare and vendor-prefixed).
pub fn is_deepseek_model(model_id: &str) -> bool {
    model_id.to_lowercase().contains("deepseek")
}

/// True when DeepSeek's thinking mode is on (it is on by default; only an
/// explicit disable turns it off).
pub fn deepseek_thinking_enabled(req: &ir::Request) -> bool {
    req.gen_params.effective_reasoning_effort().as_deref() != Some("none")
}

/// True when the request must replay `reasoning_content` on history: a
/// DeepSeek model, thinking on, and tools declared.
pub fn deepseek_roundtrip_required(req: &ir::Request, model_id: &str) -> bool {
    is_deepseek_model(model_id) && !req.tools.is_empty() && deepseek_thinking_enabled(req)
}

/// Shape a Chat Completions body for DeepSeek's thinking-mode rule. Returns
/// true when the body was touched.
pub fn apply_deepseek_reasoning_roundtrip(
    body: &mut Map<String, Value>,
    req: &ir::Request,
    model_id: &str,
    has_tools: bool,
) -> bool {
    if !is_deepseek_model(model_id) || !deepseek_thinking_enabled(req) {
        return false;
    }
    if !has_tools {
        return false;
    }
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return false;
    };
    let mut changed = false;
    for m in messages.iter_mut() {
        let Some(m) = m.as_object_mut() else { continue };
        if m.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if !m.contains_key("reasoning_content") {
            m.insert("reasoning_content".to_string(), json!(""));
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_with_tools() -> ir::Request {
        ir::Request {
            model: "deepseek-v4".into(),
            messages: vec![ir::Message {
                role: ir::Role::Assistant,
                parts: vec![ir::Part::Text(ir::TextPart {
                    text: "yo".into(),
                    cache_control: None,
                })],
            }],
            tools: vec![ir::Tool {
                name: "f".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn model_detection_is_a_substring_match() {
        assert!(is_deepseek_model("deepseek-reasoner"));
        assert!(is_deepseek_model("deepseek-ai/DeepSeek-V3.2"));
        assert!(is_deepseek_model("DeepSeek-R1"));
        assert!(!is_deepseek_model("gpt-4o"));
    }

    #[test]
    fn roundtrip_applies_only_with_tools_and_thinking() {
        let r = req_with_tools();
        assert!(deepseek_roundtrip_required(&r, "deepseek-v4"));
        let mut r2 = r.clone();
        r2.tools.clear();
        assert!(!deepseek_roundtrip_required(&r2, "deepseek-v4"));
        let mut r3 = r.clone();
        r3.gen_params.reasoning_effort = Some("none".into());
        assert!(!deepseek_roundtrip_required(&r3, "deepseek-v4"));
        assert!(!deepseek_roundtrip_required(&r, "gpt-4o"));
    }

    #[test]
    fn history_reasoning_is_padded() {
        let r = req_with_tools();
        let mut body = Map::new();
        body.insert(
            "messages".to_string(),
            json!([{"role": "assistant", "content": "x"},
                   {"role": "user", "content": "y"}]),
        );
        assert!(apply_deepseek_reasoning_roundtrip(
            &mut body,
            &r,
            "deepseek-v4",
            true
        ));
        assert_eq!(body["messages"][0]["reasoning_content"], json!(""));
        assert!(body["messages"][1].get("reasoning_content").is_none());
        // Idempotent.
        assert!(!apply_deepseek_reasoning_roundtrip(
            &mut body,
            &r,
            "deepseek-v4",
            true
        ));
        // Untouched without tools.
        let mut body2 = Map::new();
        body2.insert("messages".to_string(), json!([{"role": "assistant"}]));
        assert!(!apply_deepseek_reasoning_roundtrip(
            &mut body2,
            &r,
            "deepseek-v4",
            false
        ));
    }
}

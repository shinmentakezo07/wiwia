//! The streaming encoder for the legacy OpenAI Completions dialect.

use serde_json::json;

use wiwi_ir as ir;
use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::machine::explain_encoder;
use wiwi_streaming::sse::sse_frame;

use super::encode::now_unix;

/// Port of `CompletionStreamEncoder` — IR deltas → `text_completion` SSE.
pub struct CompletionStreamEncoder {
    model: String,
    req_id: String,
    include_usage: bool,
    usage: Option<dl::UsageFinal>,
    stop: ir::StopReason,
    suppressed_tool: bool,
    created: i64,
}

impl CompletionStreamEncoder {
    pub fn new(model: impl Into<String>, req_id: impl Into<String>, include_usage: bool) -> Self {
        CompletionStreamEncoder {
            model: model.into(),
            req_id: req_id.into(),
            include_usage,
            usage: None,
            stop: ir::StopReason::Stop,
            suppressed_tool: false,
            created: now_unix(),
        }
    }

    fn shell(&self, text: &str, finish: Option<&str>) -> Vec<u8> {
        let chunk = json!({
            "id": format!("cmpl-{}", self.req_id),
            "object": "text_completion",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "text": text, "finish_reason": finish}],
        });
        sse_frame("", &serde_json::to_vec(&chunk).unwrap_or_default(), None)
    }

    /// Port of `feed`.
    pub fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match d {
            dl::IRStreamDelta::StreamStart(_) => Some(self.shell("", None)),
            dl::IRStreamDelta::TextDelta(t) => Some(self.shell(&t.text, None)),
            dl::IRStreamDelta::ToolCallOpen(_) | dl::IRStreamDelta::ToolCallArgsDelta(_) => {
                self.suppressed_tool = true;
                None
            }
            dl::IRStreamDelta::ToolCallClose(_) => None,
            dl::IRStreamDelta::UsageFinal(u) => {
                self.usage = Some(u.clone());
                None
            }
            dl::IRStreamDelta::Finish(f) => {
                self.stop = f.stop_reason.unwrap_or(ir::StopReason::Stop);
                None // emitted by final_frame()
            }
            dl::IRStreamDelta::StreamError(e) => {
                let etype = dl::stream_error_type(e);
                let err = json!({"error": {"message": e.message, "type": etype, "code": etype}});
                Some(sse_frame(
                    "",
                    &serde_json::to_vec(&err).unwrap_or_default(),
                    None,
                ))
            }
            _ => None,
        }
    }

    pub fn explain(&self) -> String {
        explain_encoder(None, &[], 0, 0, 0, self.usage.is_some())
    }

    /// Port of `final_frame`.
    pub fn final_frame(
        &mut self,
        usage: Option<dl::UsageFinal>,
        stop: Option<ir::StopReason>,
    ) -> Vec<u8> {
        let u = usage.or_else(|| self.usage.clone()).unwrap_or_default();
        let mut stop = stop.unwrap_or(self.stop);
        if self.suppressed_tool || tr::ir_to_openai_finish_typed(stop) == "tool_calls" {
            stop = ir::StopReason::Stop;
        }
        let finish = tr::ir_to_openai_finish_typed(stop);
        let mut out = self.shell("", Some(finish));
        if self.include_usage {
            let prompt_incl = tr::inclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
            let chunk = json!({
                "id": format!("cmpl-{}", self.req_id),
                "object": "text_completion",
                "created": self.created,
                "model": self.model,
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt_incl,
                    "completion_tokens": u.output,
                    "total_tokens": prompt_incl + u.output,
                },
            });
            out.extend(sse_frame(
                "",
                &serde_json::to_vec(&chunk).unwrap_or_default(),
                None,
            ));
        }
        out
    }
}

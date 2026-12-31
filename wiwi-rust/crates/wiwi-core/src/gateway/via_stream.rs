//! Force-stream reassembly: the complete_via_stream event fold.

use super::*;

pub(crate) fn via_stream_connect_transport_error(e: &reqwest::Error) -> WiwiError {
    let timeout = e.is_timeout();
    let name = transport_exc_name(e, false);
    WiwiError::retryable(
        if timeout { 504 } else { 502 },
        if timeout {
            "timeout"
        } else {
            "api_connection_error"
        },
        format!("upstream {name}"),
    )
}

/// Python `_complete_via_stream._apply_event` + the loop-trip check its read
/// loop runs after each event (and after `parser.flush()`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_via_stream_event(
    gw: &Gateway,
    adapter: &mut dyn ProviderAdapter,
    ctx: &mut RequestContext,
    tool_schemas: &HashMap<String, Map<String, Value>>,
    acc: &mut ViaStreamTurnBuilder,
    loop_detector: &mut LoopDetector,
    loop_limit: i64,
    event: &str,
    data: &str,
    saw_content: &mut bool,
) -> Result<(), WiwiError> {
    let mut loop_tripped = false;
    for d in adapter.decode_stream_event(event, data) {
        if ctx.first_token_at.is_none() && delta_has_content(&d) {
            ctx.first_token_at = Some(std::time::Instant::now());
        }
        let content = match &d {
            dl::IRStreamDelta::TextDelta(t) => {
                if loop_detector.feed(&t.text) {
                    loop_tripped = true;
                }
                delta_has_content(&d)
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                if loop_detector.feed(&t.text) {
                    loop_tripped = true;
                }
                delta_has_content(&d)
            }
            dl::IRStreamDelta::ToolCallOpen(_) | dl::IRStreamDelta::ServerToolResultDelta(_) => {
                true
            }
            _ => false,
        };
        let _ = acc.apply(gw, ctx, tool_schemas, d)?;
        if content {
            *saw_content = true;
        }
    }
    if loop_tripped {
        return Err(WiwiError::new(
            400,
            "api_error",
            format!("model loop detected ({loop_limit} repeating chunks)"),
        ));
    }
    Ok(())
}

pub(crate) fn usage_final_from_start(s: &dl::StreamStart) -> dl::UsageFinal {
    dl::UsageFinal {
        prompt: s.prompt,
        cached: s.cached,
        cache_creation: s.cache_creation,
        ..Default::default()
    }
}

pub(crate) fn usage_final_of(u: &ir::Usage) -> dl::UsageFinal {
    dl::UsageFinal {
        prompt: u.prompt_tokens,
        cached: u.cached_tokens,
        reasoning: u.reasoning_tokens,
        output: u.completion_tokens,
        cache_creation: u.cache_creation_tokens,
        estimated: u.estimated,
        cost: 0.0,
        cached_in_prompt: u.cached_in_prompt,
    }
}

/// Fold state for `_complete_via_stream` reassembly. Kept separate from the
/// pump task so the bounded channel can be drained while the pump is running.
#[derive(Default)]
pub(crate) struct ViaStreamTurnBuilder {
    pub(crate) text_parts: Vec<String>,
    pub(crate) think_stream: Vec<dl::IRStreamDelta>,
    pub(crate) tool_calls: Vec<ir::ToolUsePart>,
    pub(crate) open_calls: HashMap<i64, ir::ToolUsePart>,
    pub(crate) arg_bufs: HashMap<i64, Vec<String>>,
    pub(crate) usage: ir::Usage,
    pub(crate) stop_reason: ir::StopReason,
    pub(crate) stop_sequence: Option<String>,
    pub(crate) server_blocks: Vec<Value>,
    pub(crate) logprobs: Option<Map<String, Value>>,
    pub(crate) saw_terminal: bool,
}

impl ViaStreamTurnBuilder {
    /// Fold one delta. Returns `Ok(true)` on `StreamEnd`, `Err` on `StreamError`.
    pub(crate) fn apply(
        &mut self,
        gw: &Gateway,
        ctx: &mut RequestContext,
        tool_schemas: &HashMap<String, Map<String, Value>>,
        d: dl::IRStreamDelta,
    ) -> Result<bool, WiwiError> {
        match d {
            dl::IRStreamDelta::StreamStart(s) => {
                ctx.stream_start_usage = Some(usage_final_from_start(&s));
            }
            dl::IRStreamDelta::TextDelta(t) => {
                self.text_parts.push(t.text);
                self.think_stream.push(dl::IRStreamDelta::StreamEnd);
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                self.think_stream.push(dl::IRStreamDelta::ThinkingDelta(t));
            }
            dl::IRStreamDelta::ToolCallOpen(o) => {
                self.open_calls.insert(
                    o.index,
                    ir::ToolUsePart {
                        id: o.id,
                        name: o.name,
                        args: Map::new(),
                        raw_args: Some(String::new()),
                        builtin: o.builtin,
                        block_type: o.block_type,
                        ..Default::default()
                    },
                );
                self.arg_bufs.insert(o.index, Vec::new());
                self.think_stream.push(dl::IRStreamDelta::StreamEnd);
            }
            dl::IRStreamDelta::ToolCallArgsDelta(a) => {
                if let Some(buf) = self.arg_bufs.get_mut(&a.index) {
                    buf.push(a.args_fragment);
                }
            }
            dl::IRStreamDelta::ToolCallClose(c) => {
                let raw = self
                    .arg_bufs
                    .remove(&c.index)
                    .map(|b| b.concat())
                    .unwrap_or_default();
                if let Some(tc) = self.open_calls.remove(&c.index) {
                    let tc = close_tool_use_args(tc, &raw);
                    gw.check_tool_args(ctx, &tc.name, &raw, tool_schemas.get(&tc.name));
                    self.tool_calls.push(tc);
                }
            }
            dl::IRStreamDelta::ServerToolResultDelta(s) => {
                self.server_blocks.push(Value::Object(s.block));
                self.think_stream.push(dl::IRStreamDelta::StreamEnd);
            }
            dl::IRStreamDelta::LogprobsDelta(l) => {
                self.logprobs = dl::merge_logprobs(self.logprobs.take(), l.logprobs.as_ref());
            }
            dl::IRStreamDelta::UsageFinal(u) => {
                self.usage = ir::Usage {
                    prompt_tokens: u.prompt,
                    completion_tokens: u.output,
                    cached_tokens: u.cached,
                    reasoning_tokens: u.reasoning,
                    cache_creation_tokens: u.cache_creation,
                    cached_in_prompt: u.cached_in_prompt,
                    estimated: u.estimated,
                };
            }
            dl::IRStreamDelta::Finish(f) => {
                self.stop_reason = f.stop_reason.unwrap_or(ir::StopReason::Stop);
                self.stop_sequence = f.stop_sequence;
                self.saw_terminal = true;
            }
            dl::IRStreamDelta::StreamEnd => {
                self.saw_terminal = true;
                return Ok(true);
            }
            dl::IRStreamDelta::StreamError(e) => {
                // Python `_complete_via_stream`: `WiwiError(502, "api_error",
                // d.message, retryable=d.kind != "status")`.
                let mut err = WiwiError::retryable(502, "api_error", e.message);
                err.retryable = e.kind != "status";
                return Err(err);
            }
        }
        Ok(false)
    }

    /// Flush still-open tool calls sorted by index, repairing `raw_args` and
    /// running advisory tool-args validation (AUDIT #534).
    pub(crate) fn flush_open_calls(
        &mut self,
        gw: &Gateway,
        ctx: &mut RequestContext,
        tool_schemas: &HashMap<String, Map<String, Value>>,
    ) {
        let mut indices: Vec<i64> = self.open_calls.keys().copied().collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(tc) = self.open_calls.remove(&idx) {
                let raw = self
                    .arg_bufs
                    .remove(&idx)
                    .map(|b| b.concat())
                    .unwrap_or_default();
                let tc = close_tool_use_args(tc, &raw);
                gw.check_tool_args(ctx, &tc.name, &raw, tool_schemas.get(&tc.name));
                self.tool_calls.push(tc);
            }
        }
    }

    pub(crate) fn into_turn(self) -> ir::AssistantTurn {
        let mut turn = ir::AssistantTurn {
            text: self.text_parts.concat(),
            tool_calls: self.tool_calls,
            stop_reason: self.stop_reason,
            stop_sequence: self.stop_sequence,
            usage: self.usage,
            server_blocks: self.server_blocks,
            logprobs: self.logprobs,
            ..Default::default()
        };
        turn.thinking = fold_thinking_parts(self.think_stream.iter());
        turn
    }
}

pub(crate) fn close_tool_use_args(mut tc: ir::ToolUsePart, raw: &str) -> ir::ToolUsePart {
    if !raw.is_empty() {
        match wiwi_streaming::partial_json::repair_to_object(raw) {
            Some(o) => tc.args = o,
            None => tc.raw_args = Some(raw.to_string()),
        }
    } else {
        tc.raw_args = Some(raw.to_string());
    }
    tc
}

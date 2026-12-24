"""OpenAI legacy Completions wire codec: ``POST /v1/completions``.

The oldest OpenAI wire shape: a bare ``prompt`` string and ``choices[].text``
instead of a chat transcript. No roles and no tool protocol, so the prompt maps
onto a single user message and the shared pipeline does everything else (auth,
routing, retries, budget, logs, billing).

Refusals here are deliberate and loud. ``logprobs``, ``best_of > 1``, ``echo`` and
a token-id ``prompt`` have no IR representation, and silently dropping a parameter
the caller sent is the failure class ``UPDATE.md`` exists to record.
"""

from __future__ import annotations

import time
from typing import Any

import orjson
import structlog

from wiwi.core.context import RequestContext
from wiwi.ir import translation as tr
from wiwi.ir import types as ir
from wiwi.streaming import deltas as dl
from wiwi.streaming.machine import explain_encoder
from wiwi.streaming.sse import sse_frame
from wiwi.wire.openai_chat import DialectError, _stop_list

log = structlog.get_logger("wiwi.wire.openai_completions")

_KNOWN_KEYS = {"model", "prompt", "suffix", "max_tokens", "max_completion_tokens",
               "temperature", "top_p", "stop", "seed", "n", "stream", "stream_options"}

# The legacy wire's own passthrough scalars (openai-python:
# ``completion_create_params``). Deliberately NOT the Chat table: the two
# surfaces spell some names with different types — ``logprobs`` is an integer
# 0-5 here and a boolean on Chat — and a shared table would have typed a
# legitimate value wrong. ``logprobs``, ``echo`` and ``best_of`` need no entry:
# anything but their no-op spelling is refused in ``decode_request``.
_TYPED_PASSTHROUGH = {
    "user": tr.wire_str,
    "frequency_penalty": tr.wire_number,
    "presence_penalty": tr.wire_number,
    "logit_bias": tr.wire_number_map,
}


def _max_token_cap(body: dict[str, Any]) -> int | None:
    """Resolve the output-token cap, preferring a usable ``max_tokens``.

    ``max_completion_tokens`` is the newer alias. Presence and usability differ:
    selecting on ``is not None`` would pick ``max_tokens`` first and then let a
    non-numeric value coerce to ``None``, discarding a good alias beside it.
    Resolve to an int first, and only consult the alias when that is genuinely
    ``None`` (so ``max_tokens: 0`` remains a real cap). An integer out of
    range raises here (``tr.check_output_cap``, AUDIT #629).
    """
    primary = tr.wire_output_cap(body.get("max_tokens"), "max_tokens")
    if primary is not None:
        return primary
    return tr.wire_output_cap(body.get("max_completion_tokens"), "max_completion_tokens")


def _prompt_text(body: dict[str, Any]) -> str:
    """Resolve the wire ``prompt`` to the text of one user turn.

    The wire allows a string, a list of strings (batch), or a list of token ids.
    Only a single string maps onto the IR: a batch of more than one and a token-id
    array are refused rather than answered for the wrong prompt.
    """
    prompt = body.get("prompt")
    if prompt is None:
        msg = "'prompt' is required"
        raise DialectError(msg)
    if isinstance(prompt, str):
        return prompt
    if isinstance(prompt, list):
        if not prompt:
            return ""
        if not all(isinstance(p, str) for p in prompt):
            msg = (
                "token-id prompts are not supported; send 'prompt' as a string")
            raise DialectError(msg)
        if len(prompt) > 1:
            msg = (
                "'prompt' may hold at most one string (multi-prompt is unsupported)")
            raise DialectError(msg)
        return prompt[0]
    msg = "'prompt' must be a string"
    raise DialectError(msg)


def decode_request(body: dict[str, Any]) -> ir.Request:
    model = body.get("model")
    if not isinstance(model, str) or not model:
        msg = "'model' is required"
        raise DialectError(msg)
    if body.get("n") not in (None, 1):
        msg = "'n' must be 1 (multiple choices unsupported)"
        raise DialectError(msg)
    for key in ("logprobs", "echo"):
        # ``false`` is the DEFAULT for both fields. A client that shares one
        # parameter template across surfaces sends them explicitly, and the
        # old ``is not None`` test turned that no-op into a 400: the request
        # asked for nothing the surface cannot do. Only a truthy request is
        # genuinely unsupported (we cannot render logprobs, and echo would
        # have to return the prompt).
        if body.get(key) not in (None, False):
            msg = f"'{key}' is not supported on this surface"
            raise DialectError(msg)
    raw_best_of = body.get("best_of")
    best_of = ir.coerce_int(raw_best_of)
    if best_of is not None and best_of > 1:
        msg = "'best_of' must be 1 (unsupported on this surface)"
        raise DialectError(msg)
    if best_of is None and raw_best_of is not None:
        # A non-integer ``best_of`` ("2", [2], 1.5) has no IR spelling, so the
        # old code left it in the body, ``carry_extras`` forwarded it, and the
        # upstream answered a question the caller never asked.
        msg = "'best_of' must be an integer"
        raise DialectError(msg)

    text = _prompt_text(body)
    suffix = body.get("suffix")
    if isinstance(suffix, str) and suffix:
        # Infill inserts generated text BEFORE the suffix. Concatenating it to
        # the prompt instead asks for a continuation AFTER the suffix.
        msg = "'suffix' is not supported on this surface"
        raise DialectError(msg)

    g = ir.GenParams(
        temperature=tr.coerce_float(body.get("temperature")),
        top_p=tr.coerce_float(body.get("top_p")),
        max_tokens=_max_token_cap(body),
        stop=_stop_list(body.get("stop")),
        seed=ir.coerce_int(body.get("seed")),
    )
    stream_opts = body.get("stream_options")
    if not isinstance(stream_opts, dict):
        stream_opts = {}
    return ir.Request(
        model=model,
        messages=[ir.Message(role="user", parts=[ir.TextPart(text)])],
        gen_params=g,
        stream=tr.wire_bool(body.get("stream")),
        stream_options_include_usage=tr.wire_bool(stream_opts.get("include_usage")),
        # A typed-wrong passthrough value is dropped, as on every surface.
        extras=tr.drop_malformed(tr.carry_extras(body, _KNOWN_KEYS),
                                 _TYPED_PASSTHROUGH),
    )


def encode_response(ctx: RequestContext, turn: ir.AssistantTurn, model: str,
                    req_id: str) -> dict[str, Any]:
    """Non-streaming body: ``choices[].text`` plus usage.

    Tool calls are dropped and the finish reason forced to ``"stop"``: this
    dialect has no tool protocol, so a ``tool_calls`` finish with no call body
    would be a turn the client can neither run nor complete (the analogue of
    AUDIT #271 on the chat surface).
    """
    finish = tr.ir_to_openai_finish(turn.stop_reason)
    if turn.tool_calls or finish == "tool_calls":
        finish = "stop"
    u = turn.usage
    # Usage convention re-base (the Chat twin's rule): OpenAI totals the
    # prompt INCLUDING cached tokens; an Anthropic-shaped upstream reports
    # input_tokens EXCLUSIVE of cache reads. Re-emit in the OpenAI convention
    # the caller of this surface parses.
    prompt_incl = tr.inclusive_prompt(u.prompt_tokens, u.cached_tokens,
                                      u.cached_in_prompt)
    return {
        "id": f"cmpl-{req_id}", "object": "text_completion",
        "created": int(time.time()), "model": model,
        "choices": [{"index": 0, "text": turn.text, "logprobs": None,
                     "finish_reason": finish}],
        "usage": {"prompt_tokens": prompt_incl,
                  "completion_tokens": u.completion_tokens,
                  "total_tokens": prompt_incl + u.completion_tokens},
    }


class CompletionStreamEncoder:
    """IR deltas -> ``text_completion`` SSE frames.

    Mirrors ``openai_chat.ChatStreamEncoder``: the chunk skeleton is built once and
    only ``choices[0]`` is mutated per delta, so a token does not allocate a whole
    frame dict. There is no tool protocol and no reasoning field on this surface,
    so ``ThinkingDelta`` and the ``ToolCall*`` family are dropped; a dropped call
    forces the finish reason to ``"stop"``. ``[DONE]`` is appended by the shared
    stream wrapper for style ``"chat"``, not here.
    """

    def __init__(self, model: str, req_id: str, include_usage: bool = False):
        self.model = model
        self.req_id = req_id
        # OpenAI semantics: usage rides only in a final frame, and only when the
        # client asked for it via ``stream_options.include_usage`` (G4).
        self._include_usage = include_usage
        self._usage: dl.UsageFinal | None = None
        self._stop = "stop"
        self._suppressed_tool = False
        self._chunk: dict[str, Any] = {
            "id": f"cmpl-{req_id}", "object": "text_completion",
            "created": int(time.time()), "model": model,
            "choices": [{"index": 0, "text": "", "finish_reason": None}],
        }
        self._choice = self._chunk["choices"][0]

    def _shell(self, text: str, finish: str | None = None) -> bytes:
        self._choice["text"] = text
        self._choice["finish_reason"] = finish
        self._chunk.pop("usage", None)
        return sse_frame("", orjson.dumps(self._chunk))

    def feed(self, d: dl.IRStreamDelta) -> bytes | None:
        if isinstance(d, dl.StreamStart):
            return self._shell("")
        if isinstance(d, dl.TextDelta):
            return self._shell(d.text)
        if isinstance(d, (dl.ToolCallOpen, dl.ToolCallArgsDelta, dl.ToolCallClose)):
            if not isinstance(d, dl.ToolCallClose):
                self._suppressed_tool = True
            return None
        if isinstance(d, dl.UsageFinal):
            self._usage = d
            return None
        if isinstance(d, dl.Finish):
            self._stop = d.stop_reason
            return None  # emitted by final_frame()
        if isinstance(d, dl.StreamError):
            # Error frame only: connection close terminates the stream, same as
            # the chat/anthropic/responses encoders. The classification is
            # shared with those surfaces rather than flattened to ``api_error``
            # — the chat dialect's ``error_body`` emits the same etype
            # verbatim (AUDIT #478).
            etype = dl.stream_error_type(d)
            err = {"error": {"message": d.message, "type": etype, "code": etype}}
            return sse_frame("", orjson.dumps(err))
        return None  # ThinkingDelta, ServerToolResultDelta, StreamEnd: nothing to send

    def explain(self) -> str:
        """Stable one-line state summary.

        This surface has no tool protocol, so the summary is correspondingly
        empty - the shape is shared so a caller can log any encoder uniformly.
        """
        return explain_encoder(None, (), 0, 0, 0, self._usage is not None)

    def final_frame(self, usage: dl.UsageFinal | None = None,
                    stop: str | None = None) -> bytes:
        u = usage or self._usage or dl.UsageFinal()
        stop = stop or self._stop
        # Consult the finish on this path too: a failover/resume rebuilds the
        # frame from state that never went through feed(Finish).
        if self._suppressed_tool or tr.ir_to_openai_finish(stop) == "tool_calls":
            stop = "stop"
        out = self._shell("", finish=tr.ir_to_openai_finish(stop))
        if self._include_usage:
            self._choice["finish_reason"] = None
            self._chunk["choices"] = []
            # Usage convention re-base (the sync twin's rule): OpenAI totals
            # the prompt INCLUDING cached tokens; an Anthropic-shaped upstream
            # reports input_tokens EXCLUSIVE of cache reads.
            prompt_incl = tr.inclusive_prompt(u.prompt, u.cached,
                                              u.cached_in_prompt)
            out += sse_frame("", orjson.dumps({
                **self._chunk,
                "usage": {"prompt_tokens": prompt_incl,
                          "completion_tokens": u.output,
                          "total_tokens": prompt_incl + u.output},
            }))
        return out

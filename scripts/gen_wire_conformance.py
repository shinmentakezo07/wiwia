"""Generate the wire-codec conformance fixture shared by Python and Rust.

Extends the IR conformance gate (`scripts/gen_ir_conformance.py`) to the
inbound wire codecs (`wiwi/wire/` ↔ `wiwi-wire`) and the provider request
encoders (`wiwi/providers/` ↔ `wiwi-providers`). The fixture records what the
PYTHON implementation returns; both suites assert themselves against it:

* tests/test_wire_conformance.py runs every vector against `wiwi.wire` and
  `wiwi.providers` (a self-check catching a careless regeneration).
* wiwi-rust/crates/wiwi-wire/tests/conformance.rs runs the wire vectors.
* wiwi-rust/crates/wiwi-providers/tests/conformance.rs runs the provider
  encode vectors.

Usage:

    python3 scripts/gen_wire_conformance.py          # rewrite the fixture
    python3 scripts/gen_wire_conformance.py --check  # verify it is current

Canonical IR JSON follows the Rust serde representation (externally tagged
Part/ToolChoice/ResponseFormat enums), so the Rust tests can deserialize a
fixture `Request`/`AssistantTurn` directly with serde_json. The Python side
projects/parses the same shape in its own test helper.
"""

from __future__ import annotations

import argparse
import copy
import json
import sys
from typing import Any

from wiwi.ir import types as ir
from wiwi.providers import registry as provider_registry
from wiwi.wire import anthropic_messages as am
from wiwi.wire import openai_chat as oc
from wiwi.wire import openai_completions as ocomp
from wiwi.wire import openai_responses as ores

FIXTURE = "tests/fixtures/wire_conformance.json"


# ---------------------------------------------------------------------------
# Canonical IR projection (Python objects -> Rust serde JSON shape)
# ---------------------------------------------------------------------------

def _canon_cache(raw: Any) -> Any:
    return raw if raw is None else dict(raw)


def _canon_part(p: Any) -> dict[str, Any]:
    if isinstance(p, ir.TextPart):
        return {"Text": {"text": p.text, "cache_control": _canon_cache(p.cache_control)}}
    if isinstance(p, ir.ImagePart):
        return {"Image": {
            "url": p.url, "b64": p.b64, "mime": p.mime,
            "file_id": p.file_id, "cache_control": _canon_cache(p.cache_control),
        }}
    if isinstance(p, ir.ToolUsePart):
        return {"ToolUse": {
            "id": p.id, "name": p.name, "args": p.args, "raw_args": p.raw_args,
            "builtin": p.builtin, "block_type": p.block_type,
            "cache_control": _canon_cache(p.cache_control),
        }}
    if isinstance(p, ir.ToolResultPart):
        return {"ToolResult": {
            "tool_use_id": p.tool_use_id, "content": p.content,
            "is_error": p.is_error, "cache_control": _canon_cache(p.cache_control),
            "block_type": p.block_type,
            "images": [_canon_part(im)["Image"] for im in p.images],
            "extra_blocks": p.extra_blocks,
        }}
    if isinstance(p, ir.ThinkingPart):
        return {"Thinking": {
            "text": p.text, "signature": p.signature,
            "block_type": p.block_type, "data": p.data,
            "encrypted_content": p.encrypted_content,
        }}
    if isinstance(p, ir.AudioPart):
        return {"Audio": {"b64": p.b64, "mime": p.mime}}
    if isinstance(p, ir.DocumentPart):
        return {"Document": {
            "b64": p.b64, "url": p.url, "mime": p.mime, "name": p.name,
            "context": p.context, "file_id": p.file_id,
            "cache_control": _canon_cache(p.cache_control),
        }}
    raise TypeError(f"unknown part {type(p).__name__}")


def _canon_tool(t: ir.Tool) -> dict[str, Any]:
    return {
        "name": t.name, "description": t.description,
        "parameters_json_schema": t.parameters_json_schema,
        "strict": t.strict, "input_examples": t.input_examples,
        "cache_control": _canon_cache(t.cache_control),
        "builtin": t.builtin, "builtin_config": t.builtin_config,
        "defer_loading": t.defer_loading,
    }


def _canon_tool_choice(tc: Any) -> Any:
    if tc is None:
        return None
    if isinstance(tc, ir.ToolChoiceAuto):
        return "Auto"
    if isinstance(tc, ir.ToolChoiceNone):
        return "None"
    if isinstance(tc, ir.ToolChoiceRequired):
        return "Required"
    if isinstance(tc, ir.ToolChoiceNamed):
        return {"Named": tc.name}
    raise TypeError(f"unknown tool_choice {type(tc).__name__}")


def _canon_response_format(rf: Any) -> Any:
    if rf is None:
        return None
    if rf.type == "text":
        return "Text"
    if rf.type == "json_object":
        return "JsonObject"
    if rf.type == "json_schema":
        return {"JsonSchema": {
            "json_schema": rf.json_schema,
            "name": rf.name, "strict": rf.strict,
        }}
    raise TypeError(f"unknown response_format type {rf.type!r}")


def _canon_gen_params(g: ir.GenParams) -> dict[str, Any]:
    return {
        "temperature": None if g.temperature is None else float(g.temperature),
        "top_p": None if g.top_p is None else float(g.top_p),
        "max_tokens": g.max_tokens,
        "stop": list(g.stop),
        "seed": g.seed,
        "n": g.n,
        "response_format": _canon_response_format(g.response_format),
        "parallel_tool_calls": g.parallel_tool_calls,
        "disable_parallel_tool_use": g.disable_parallel_tool_use,
        "reasoning_effort": g.reasoning_effort,
        "thinking_budget": g.thinking_budget,
        "effort": g.effort,
        "thinking_type": g.thinking_type,
        "top_k": g.top_k,
    }


def _canon_request(req: ir.Request) -> dict[str, Any]:
    return {
        "model": req.model,
        "messages": [
            {"role": m.role, "parts": [_canon_part(p) for p in m.parts]}
            for m in req.messages
        ],
        "tools": [_canon_tool(t) for t in req.tools],
        "tool_choice": _canon_tool_choice(req.tool_choice),
        "gen_params": _canon_gen_params(req.gen_params),
        "stream": req.stream,
        "stream_options_include_usage": req.stream_options_include_usage,
        "extras": req.extras,
    }


def _canon_usage(u: ir.Usage) -> dict[str, Any]:
    return {
        "prompt_tokens": u.prompt_tokens,
        "completion_tokens": u.completion_tokens,
        "cached_tokens": u.cached_tokens,
        "reasoning_tokens": u.reasoning_tokens,
        "estimated": u.estimated,
        "cache_creation_tokens": u.cache_creation_tokens,
        "cached_in_prompt": u.cached_in_prompt,
    }


def _canon_thinking(p: ir.ThinkingPart) -> dict[str, Any]:
    return {
        "text": p.text, "signature": p.signature,
        "block_type": p.block_type, "data": p.data,
        "encrypted_content": p.encrypted_content,
    }


def _canon_tool_use(p: ir.ToolUsePart) -> dict[str, Any]:
    return {
        "id": p.id, "name": p.name, "args": p.args, "raw_args": p.raw_args,
        "builtin": p.builtin, "block_type": p.block_type,
        "cache_control": _canon_cache(p.cache_control),
    }


def _canon_turn(turn: ir.AssistantTurn) -> dict[str, Any]:
    return {
        "text": turn.text,
        "thinking": [_canon_thinking(t) for t in turn.thinking],
        "tool_calls": [_canon_tool_use(t) for t in turn.tool_calls],
        "stop_reason": turn.stop_reason,
        "stop_sequence": turn.stop_sequence,
        "usage": _canon_usage(turn.usage),
        "server_blocks": turn.server_blocks,
        "logprobs": turn.logprobs,
        "refusal": turn.refusal,
    }


# ---------------------------------------------------------------------------
# Canonical IR parsing (Rust serde JSON shape -> Python objects)
# ---------------------------------------------------------------------------

def _parse_part(d: dict[str, Any]) -> Any:
    tag, body = next(iter(d.items()))
    if tag == "Text":
        return ir.TextPart(text=body["text"], cache_control=body.get("cache_control"))
    if tag == "Image":
        return ir.ImagePart(
            url=body.get("url"), b64=body.get("b64"),
            mime=body.get("mime", "image/png"), file_id=body.get("file_id"),
            cache_control=body.get("cache_control"),
        )
    if tag == "ToolUse":
        return ir.ToolUsePart(
            id=body["id"], name=body["name"], args=body.get("args", {}),
            raw_args=body.get("raw_args"), builtin=body.get("builtin"),
            block_type=body.get("block_type", "tool_use"),
            cache_control=body.get("cache_control"),
        )
    if tag == "ToolResult":
        return ir.ToolResultPart(
            tool_use_id=body["tool_use_id"], content=body["content"],
            is_error=body.get("is_error", False),
            cache_control=body.get("cache_control"),
            block_type=body.get("block_type", "tool_result"),
            images=[_parse_part({"Image": im}) for im in body.get("images", [])],
            extra_blocks=body.get("extra_blocks", []),
        )
    if tag == "Thinking":
        return ir.ThinkingPart(
            text=body["text"], signature=body.get("signature"),
            block_type=body.get("block_type", "thinking"),
            data=body.get("data"),
            encrypted_content=body.get("encrypted_content"),
        )
    if tag == "Audio":
        return ir.AudioPart(b64=body.get("b64"), mime=body.get("mime", "audio/wav"))
    if tag == "Document":
        return ir.DocumentPart(
            b64=body.get("b64"), url=body.get("url"),
            mime=body.get("mime", "application/pdf"), name=body.get("name"),
            context=body.get("context"), file_id=body.get("file_id"),
            cache_control=body.get("cache_control"),
        )
    raise TypeError(f"unknown Part tag {tag!r}")


def parse_request(d: dict[str, Any]) -> ir.Request:
    tc_raw = d.get("tool_choice")
    if tc_raw is None:
        tc: Any = None
    elif tc_raw == "Auto":
        tc = ir.ToolChoiceAuto()
    elif tc_raw == "None":
        tc = ir.ToolChoiceNone()
    elif tc_raw == "Required":
        tc = ir.ToolChoiceRequired()
    else:
        tc = ir.ToolChoiceNamed(name=tc_raw["Named"])
    gp_raw = d.get("gen_params", {})
    rf_raw = gp_raw.get("response_format")
    if rf_raw is None:
        rf: Any = None
    elif rf_raw == "Text":
        rf = ir.ResponseFormat(type="text")
    elif rf_raw == "JsonObject":
        rf = ir.ResponseFormat(type="json_object")
    else:
        js = rf_raw["JsonSchema"]
        rf = ir.ResponseFormat(
            type="json_schema", json_schema=js.get("json_schema"),
            name=js.get("name"), strict=js.get("strict"),
        )
    gp = ir.GenParams(
        temperature=gp_raw.get("temperature"),
        top_p=gp_raw.get("top_p"),
        max_tokens=gp_raw.get("max_tokens"),
        stop=list(gp_raw.get("stop", [])),
        seed=gp_raw.get("seed"),
        n=gp_raw.get("n", 1),
        response_format=rf,
        parallel_tool_calls=gp_raw.get("parallel_tool_calls"),
        disable_parallel_tool_use=gp_raw.get("disable_parallel_tool_use"),
        reasoning_effort=gp_raw.get("reasoning_effort"),
        thinking_budget=gp_raw.get("thinking_budget"),
        effort=gp_raw.get("effort"),
        thinking_type=gp_raw.get("thinking_type"),
        top_k=gp_raw.get("top_k"),
    )
    tools = [
        ir.Tool(
            name=t["name"], description=t.get("description", ""),
            parameters_json_schema=t.get("parameters_json_schema", {"type": "object"}),
            strict=t.get("strict"), input_examples=t.get("input_examples"),
            cache_control=t.get("cache_control"), builtin=t.get("builtin"),
            builtin_config=t.get("builtin_config"),
            defer_loading=t.get("defer_loading"),
        )
        for t in d.get("tools", [])
    ]
    return ir.Request(
        model=d["model"],
        messages=[
            ir.Message(role=m["role"], parts=[_parse_part(p) for p in m["parts"]])
            for m in d.get("messages", [])
        ],
        tools=tools,
        tool_choice=tc,
        gen_params=gp,
        stream=d.get("stream", False),
        stream_options_include_usage=d.get("stream_options_include_usage", False),
        extras=dict(d.get("extras", {})),
    )


def parse_turn(d: dict[str, Any]) -> ir.AssistantTurn:
    u = d.get("usage", {})
    return ir.AssistantTurn(
        text=d.get("text", ""),
        thinking=[
            ir.ThinkingPart(
                text=t["text"], signature=t.get("signature"),
                block_type=t.get("block_type", "thinking"), data=t.get("data"),
                encrypted_content=t.get("encrypted_content"),
            )
            for t in d.get("thinking", [])
        ],
        tool_calls=[
            ir.ToolUsePart(
                id=t["id"], name=t["name"], args=t.get("args", {}),
                raw_args=t.get("raw_args"), builtin=t.get("builtin"),
                block_type=t.get("block_type", "tool_use"),
                cache_control=t.get("cache_control"),
            )
            for t in d.get("tool_calls", [])
        ],
        stop_reason=d.get("stop_reason", "stop"),
        stop_sequence=d.get("stop_sequence"),
        usage=ir.Usage(
            prompt_tokens=u.get("prompt_tokens", 0),
            completion_tokens=u.get("completion_tokens", 0),
            cached_tokens=u.get("cached_tokens", 0),
            reasoning_tokens=u.get("reasoning_tokens", 0),
            estimated=u.get("estimated", False),
            cache_creation_tokens=u.get("cache_creation_tokens", 0),
            cached_in_prompt=u.get("cached_in_prompt"),
        ),
        server_blocks=list(d.get("server_blocks", [])),
        logprobs=d.get("logprobs"),
        refusal=d.get("refusal"),
    )


# ---------------------------------------------------------------------------
# Streaming delta construction
# ---------------------------------------------------------------------------

def parse_delta(d: Any) -> Any:
    from wiwi.streaming import deltas as dl

    if d == "StreamEnd":
        return dl.StreamEnd()
    tag, body = next(iter(d.items()))
    if tag == "StreamStart":
        return dl.StreamStart(
            model=body["model"], group=body.get("group", ""),
            prompt=body.get("prompt", 0), cached=body.get("cached", 0),
            cache_creation=body.get("cache_creation", 0),
        )
    if tag == "TextDelta":
        return dl.TextDelta(text=body["text"])
    if tag == "ThinkingDelta":
        return dl.ThinkingDelta(
            text=body["text"], signature=body.get("signature"),
            block_type=body.get("block_type"), data=body.get("data"),
            encrypted_content=body.get("encrypted_content"),
        )
    if tag == "ToolCallOpen":
        return dl.ToolCallOpen(
            index=body["index"], id=body["id"], name=body["name"],
            builtin=body.get("builtin"), block_type=body.get("block_type", "tool_use"),
        )
    if tag == "ToolCallArgsDelta":
        return dl.ToolCallArgsDelta(index=body["index"], args_fragment=body["args_fragment"])
    if tag == "ToolCallClose":
        return dl.ToolCallClose(index=body["index"])
    if tag == "ServerToolResultDelta":
        return dl.ServerToolResultDelta(
            index=body["index"], block=body.get("block", {}),
            builtin=body.get("builtin"),
        )
    if tag == "LogprobsDelta":
        return dl.LogprobsDelta(logprobs=body.get("logprobs"))
    if tag == "UsageFinal":
        return dl.UsageFinal(
            prompt=body.get("prompt", 0), cached=body.get("cached", 0),
            reasoning=body.get("reasoning", 0), output=body.get("output", 0),
            cache_creation=body.get("cache_creation", 0),
            estimated=body.get("estimated", False), cost=body.get("cost", 0.0),
            cached_in_prompt=body.get("cached_in_prompt"),
        )
    if tag == "Finish":
        return dl.Finish(
            stop_reason=body.get("stop_reason", "stop"),
            stop_sequence=body.get("stop_sequence"),
        )
    if tag == "StreamError":
        return dl.StreamError(
            message=body["message"], kind=body.get("kind", "unknown"),
            status=body.get("status"), etype=body.get("etype"),
        )
    raise TypeError(f"unknown delta tag {tag!r}")


def ev_start(model: str = "m1") -> dict[str, Any]:
    return {"StreamStart": {
        "model": model, "group": "", "prompt": 10, "cached": 2, "cache_creation": 0,
    }}


def ev_text(text: str) -> dict[str, Any]:
    return {"TextDelta": {"text": text}}


def ev_usage(**kw: Any) -> dict[str, Any]:
    base = {
        "prompt": 10, "cached": 2, "reasoning": 1, "output": 5,
        "cache_creation": 0, "estimated": False, "cost": 0.0,
        "cached_in_prompt": False,
    }
    base.update(kw)
    return {"UsageFinal": base}


def ev_finish(stop: str = "stop", seq: str | None = None) -> dict[str, Any]:
    return {"Finish": {"stop_reason": stop, "stop_sequence": seq}}


def _normalize_times(value: Any) -> Any:
    """Replace wall-clock fields every encoder stamps with `int(time.time())`."""
    if isinstance(value, dict):
        out = {}
        for k, v in value.items():
            if k in ("created", "created_at") and isinstance(v, int):
                out[k] = 0
            else:
                out[k] = _normalize_times(v)
        return out
    if isinstance(value, list):
        return [_normalize_times(v) for v in value]
    return value


def _sse_to_json(frames: list[bytes]) -> list[dict[str, Any]]:
    """Parse SSE bytes into normalized (event, JSON data) events.

    Normalizing `created`/`created_at` and comparing parsed JSON (not bytes)
    keeps the fixture independent of wall-clock seconds and of JSON key order;
    the frame-level byte shape is already covered by both crates' SSE tests.
    """
    import orjson

    out: list[dict[str, Any]] = []
    raw_chunks: list[bytes] = []
    for blob in frames:
        if not blob:
            continue
        raw_chunks.extend(part for part in blob.split(b"\n\n") if part.strip())
    for frame in raw_chunks:
        event = ""
        data_lines: list[str] = []
        for line in frame.decode("utf-8").splitlines():
            if line.startswith("event: "):
                event = line[len("event: "):]
            elif line.startswith("data: "):
                data_lines.append(line[len("data: "):])
        data_raw = "\n".join(data_lines)
        if data_raw == "[DONE]":
            data: Any = "[DONE]"
        else:
            data = _normalize_times(orjson.loads(data_raw))
        out.append({"event": event, "data": data})
    return out


def _run_stream(dialect: str, model: str, req_id: str, events: list[Any],
                include_usage: bool = False) -> list[dict[str, Any]]:
    if dialect == "openai_chat":
        enc: Any = oc.ChatStreamEncoder(model, req_id, include_usage)
    elif dialect == "anthropic_messages":
        enc = am.AnthropicStreamEncoder(model, req_id)
    elif dialect == "openai_responses":
        enc = ores.ResponsesStreamEncoder(model, req_id)
    else:
        enc = ocomp.CompletionStreamEncoder(model, req_id, include_usage)

    frames: list[bytes] = []
    saw_error = False
    for spec in events:
        d = parse_delta(spec)
        got = enc.feed(d)
        if got:
            frames.append(got)
        if d.__class__.__name__ == "StreamError":
            saw_error = True
    if not saw_error:
        if dialect == "openai_responses":
            frames.append(enc._completed())
        else:
            frames.append(enc.final_frame())
    return _sse_to_json(frames)


# ---------------------------------------------------------------------------
# Fixture cases
# ---------------------------------------------------------------------------

def _safe_decode(fn: Any, body: dict[str, Any], *args: Any) -> dict[str, Any]:
    try:
        return {"ok": _canon_request(fn(copy.deepcopy(body), *args))}
    except Exception as exc:  # noqa: BLE001 - deliberately total
        return {"raise": str(exc)}


def _safe_call(fn: Any, *args: Any) -> dict[str, Any]:
    try:
        value = fn(*args)
        if isinstance(value, dict):
            value = _normalize_times(value)
        return {"ok": value}
    except Exception as exc:  # noqa: BLE001
        return {"raise": str(exc)}


def _decode_cases() -> list[dict[str, Any]]:
    chat_bodies: list[dict[str, Any]] = [
        {
            "model": "gpt-x",
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
            ],
            "stream": True,
            "stream_options": {"include_usage": True},
            "temperature": 0.5,
            "top_p": 0.9,
            "max_tokens": 128,
            "stop": ["END"],
            "seed": 7,
        },
        {
            "model": "gpt-x",
            "messages": [
                {"role": "developer", "content": [{"type": "text", "text": "dev"}]},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "look"},
                        {"type": "image_url", "image_url": {"url": "https://x/a.png"}},
                    ],
                },
                {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "id": "call_1", "type": "function",
                            "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"},
                        },
                    ],
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "result"},
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "lookup", "description": "find",
                    "parameters": {"type": "object", "properties": {"q": {"type": "string"}}},
                },
            }],
            "tool_choice": {"type": "function", "function": {"name": "lookup"}},
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "out", "strict": True,
                    "schema": {"type": "object"},
                },
            },
            "parallel_tool_calls": False,
            "max_completion_tokens": 64,
            "user": "u1",
        },
        {
            "model": "gpt-x",
            "messages": [
                {"role": "user", "content": "legacy"},
                {
                    "role": "assistant", "content": None,
                    "function_call": {"name": "f", "arguments": "{\"a\":1}"},
                },
                {"role": "function", "name": "f", "content": "ok"},
            ],
            "functions": [{"name": "f", "description": "d", "parameters": {"type": "object"}}],
            "function_call": "auto",
            "stop": "END",
            "presence_penalty": 0.25,
        },
        {"model": "gpt-x", "messages": "not-a-list"},
        {"model": "gpt-x", "messages": [], "n": 2},
        {"messages": [{"role": "user", "content": "hi"}]},
    ]
    anthropic_bodies: list[dict[str, Any]] = [
        {
            "model": "claude-x",
            "max_tokens": 256,
            "system": "sys",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "hello"},
                ]},
            ],
            "temperature": 0.2,
            "top_p": 0.8,
            "top_k": 40,
            "stop_sequences": ["DONE"],
            "stream": True,
        },
        {
            "model": "claude-x",
            "max_tokens": 512,
            "system": [
                {"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "extra"},
            ],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "image",
                            "source": {
                                "type": "base64", "media_type": "image/jpeg",
                                "data": "QUJD",
                            },
                            "cache_control": {"type": "ephemeral"},
                        },
                        {
                            "type": "document",
                            "source": {
                                "type": "base64", "media_type": "application/pdf",
                                "data": "UERG",
                            },
                            "title": "doc", "context": "ctx",
                        },
                    ],
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                        {
                            "type": "tool_use", "id": "tu_1", "name": "lookup",
                            "input": {"q": "x"},
                        },
                    ],
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result", "tool_use_id": "tu_1",
                            "content": [{"type": "text", "text": "found"}],
                            "is_error": False,
                        },
                    ],
                },
            ],
            "tools": [{
                "name": "lookup", "description": "find",
                "input_schema": {"type": "object"},
                "cache_control": {"type": "ephemeral"},
            }],
            "tool_choice": {"type": "tool", "name": "lookup", "disable_parallel_tool_use": True},
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "output_config": {"effort": "high"},
            "metadata": {"user_id": "u"},
        },
        {"model": "claude-x"},
        {"system": "x", "messages": []},
        {"model": "claude-x", "messages": "bad"},
    ]
    responses_bodies: list[dict[str, Any]] = [
        {
            "model": "gpt-x",
            "instructions": "be terse",
            "input": "hi",
            "stream": True,
            "temperature": 0.4,
            "max_output_tokens": 100,
            "top_p": 0.95,
            "reasoning": {"effort": "high"},
            "text": {"format": {"type": "json_object"}},
        },
        {
            "model": "gpt-x",
            "input": [
                {
                    "type": "message", "role": "user", "content": [
                        {"type": "input_text", "text": "look"},
                        {"type": "input_image", "image_url": "https://x/a.png"},
                        {
                            "type": "input_file", "filename": "a.pdf",
                            "file_data": "data:application/pdf;base64,UERG",
                        },
                        {
                            "type": "input_audio",
                            "input_audio": {"data": "QUJD", "format": "mp3"},
                        },
                    ],
                },
                {
                    "type": "function_call", "call_id": "call_1",
                    "name": "lookup", "arguments": "{\"q\":\"x\"}",
                },
                {
                    "type": "function_call_output", "call_id": "call_1",
                    "output": "found",
                },
                {
                    "type": "reasoning", "id": "rs_1",
                    "summary": [{"type": "summary_text", "text": "thought"}],
                    "encrypted_content": "ENC",
                },
            ],
            "tools": [{
                "type": "function", "name": "lookup", "description": "find",
                "parameters": {"type": "object"}, "strict": True,
            }],
            "tool_choice": {"type": "function", "name": "lookup"},
            "parallel_tool_calls": True,
        },
        {"model": "gpt-x", "input": 5},
        {"model": "gpt-x", "previous_response_id": "resp_1"},
        {"input": "hi"},
    ]
    completions_bodies: list[dict[str, Any]] = [
        {
            "model": "gpt-x", "prompt": "hello",
            "temperature": 0.1, "max_tokens": 32, "stop": ["X"],
            "stream": True, "stream_options": {"include_usage": True},
            "seed": 3,
        },
        {"model": "gpt-x", "prompt": ["one"]},
        {"model": "gpt-x", "prompt": 5},
        {"model": "gpt-x", "prompt": "hi", "logprobs": True},
        {"model": "gpt-x", "prompt": "hi", "echo": True},
        {"model": "gpt-x", "prompt": "hi", "best_of": 2},
        {"model": "gpt-x", "prompt": "hi", "suffix": "end"},
        {"model": "gpt-x", "prompt": "hi", "best_of": "2"},
        {"model": "gpt-x"},
    ]

    cases: list[dict[str, Any]] = []
    specs = [
        ("openai_chat", oc.decode_request, chat_bodies),
        ("anthropic_messages", am.decode_request, anthropic_bodies),
        ("openai_responses", ores.decode_request, responses_bodies),
        ("openai_completions", ocomp.decode_request, completions_bodies),
    ]
    for dialect, fn, bodies in specs:
        cases.append({
            "name": f"decode:{dialect}",
            "dialect": dialect,
            "inputs": bodies,
            "expect": [_safe_decode(fn, b) for b in bodies],
        })
    return cases


def _sample_turns() -> list[dict[str, Any]]:
    usage = {
        "prompt_tokens": 100, "completion_tokens": 20, "cached_tokens": 30,
        "reasoning_tokens": 4, "estimated": False, "cache_creation_tokens": 5,
        "cached_in_prompt": False,
    }
    return [
        _canon_turn(ir.AssistantTurn(
            text="hello", stop_reason="stop", usage=ir.Usage(**usage),
        )),
        _canon_turn(ir.AssistantTurn(
            text="",
            thinking=[
                ir.ThinkingPart(text="think", signature="sig"),
                ir.ThinkingPart(text="", block_type="redacted_thinking", data="BLOB"),
            ],
            tool_calls=[
                ir.ToolUsePart(
                    id="call_1", name="lookup", args={"q": "x"},
                    raw_args="{\"q\":\"x\"}",
                ),
                ir.ToolUsePart(
                    id="call_b", name="web_search", args={"query": "x"},
                    builtin="web_search",
                ),
            ],
            stop_reason="tool_call",
            stop_sequence="SEQ",
            usage=ir.Usage(**{**usage, "cached_in_prompt": True}),
            logprobs={"content": [{"token": "a", "logprob": -0.1}]},
        )),
        _canon_turn(ir.AssistantTurn(
            text="refused", refusal="refused", stop_reason="content_filter",
            usage=ir.Usage(**usage),
        )),
        _canon_turn(ir.AssistantTurn(
            text="partial", stop_reason="length",
            usage=ir.Usage(**{**usage, "cached_in_prompt": True}),
        )),
    ]


def _encode_cases() -> list[dict[str, Any]]:
    turns = _sample_turns()
    cases: list[dict[str, Any]] = []
    specs = [
        ("openai_chat", oc.encode_response),
        ("anthropic_messages", am.encode_response),
        ("openai_responses", ores.encode_response),
        ("openai_completions", ocomp.encode_response),
    ]
    from wiwi.core.context import RequestContext

    for dialect, fn in specs:
        inputs = []
        expects = []
        for i, turn in enumerate(turns):
            ctx = RequestContext(surface="chat", ir_req=ir.Request(model="m", messages=[]))
            model = "m1"
            req_id = f"req{i}"
            inputs.append({"turn": turn, "model": model, "req_id": req_id})
            expects.append(_safe_call(
                lambda c=ctx, t=turn, mod=model, rid=req_id, f=fn:
                    f(c, parse_turn(t), mod, rid)
            ))
        cases.append({
            "name": f"encode_response:{dialect}",
            "dialect": dialect,
            "inputs": inputs,
            "expect": expects,
        })
    return cases


def _error_cases() -> list[dict[str, Any]]:
    statuses = [400, 401, 402, 403, 404, 408, 429, 500, 502, 503, 504, 529]
    etypes = ["invalid_request", "timeout", "budget_exceeded", "overloaded",
              "rate_limit", "context_window_exceeded", "api_error", ""]
    inputs = [
        {"status": s, "etype": e, "message": f"m{s}-{e}", "request_id": "r1"}
        for s in statuses for e in etypes
    ]
    cases: list[dict[str, Any]] = []
    for dialect, fn in [
        ("openai_chat", oc.error_body),
        ("anthropic_messages", am.error_body),
        ("openai_responses", ores.error_body),
        ("openai_completions", oc.error_body),
    ]:
        cases.append({
            "name": f"error_body:{dialect}",
            "dialect": dialect,
            "inputs": inputs,
            "expect": [
                _safe_call(
                    lambda p=p, f=fn, d=dialect:
                        f(p["status"], p["etype"], p["message"], p["request_id"])
                        if d == "anthropic_messages"
                        else f(p["status"], p["etype"], p["message"])
                )
                for p in inputs
            ],
        })
    return cases


def _stream_cases() -> list[dict[str, Any]]:
    text_events = [
        ev_start(), ev_text("Hello"), ev_text(" world"),
        ev_usage(), ev_finish("stop", "SEQ"), "StreamEnd",
    ]
    tool_events = [
        ev_start(),
        {"ThinkingDelta": {
            "text": "ponder", "signature": "sig", "block_type": None,
            "data": None, "encrypted_content": None,
        }},
        ev_text("before"),
        {"ToolCallOpen": {
            "index": 0, "id": "call_1", "name": "lookup",
            "builtin": None, "block_type": "tool_use",
        }},
        {"ToolCallArgsDelta": {"index": 0, "args_fragment": "{\"q\":"}},
        {"ToolCallArgsDelta": {"index": 0, "args_fragment": "\"x\"}"}},
        {"ToolCallClose": {"index": 0}},
        ev_text("after"),
        ev_usage(),
        ev_finish("tool_call"),
        "StreamEnd",
    ]
    error_events = [
        ev_start(), ev_text("hi"),
        {"StreamError": {
            "message": "boom", "kind": "timeout", "status": 504, "etype": None,
        }},
    ]
    logprobs_events = [
        ev_start(), ev_text("a"),
        {"LogprobsDelta": {"logprobs": {"content": [{"token": "a", "logprob": -0.5}]}}},
        ev_usage(), ev_finish("stop"), "StreamEnd",
    ]
    cases: list[dict[str, Any]] = []
    specs = [
        ("openai_chat", False),
        ("openai_chat", True),
        ("anthropic_messages", False),
        ("openai_responses", False),
        ("openai_completions", False),
        ("openai_completions", True),
    ]
    for dialect, include_usage in specs:
        inputs = []
        expects = []
        for i, events in enumerate([text_events, tool_events, error_events, logprobs_events]):
            model = "m1"
            req_id = f"s{i}"
            inputs.append({
                "model": model, "req_id": req_id, "include_usage": include_usage,
                "events": events,
            })
            expects.append({
                "ok": _run_stream(dialect, model, req_id, events, include_usage),
            })
        suffix = ":usage" if include_usage else ""
        cases.append({
            "name": f"stream:{dialect}{suffix}",
            "dialect": dialect,
            "inputs": inputs,
            "expect": expects,
        })
    return cases


def _provider_requests() -> list[dict[str, Any]]:
    """A representative request set exercising the providers' encode paths."""

    def base() -> ir.Request:
        return ir.Request(
            model="m",
            messages=[
                ir.Message(role="system", parts=[ir.TextPart("be terse")]),
                ir.Message(role="user", parts=[ir.TextPart("hi")]),
                ir.Message(role="assistant", parts=[
                    ir.ToolUsePart(id="call_1", name="lookup", args={"q": "x"}),
                ]),
                ir.Message(role="tool", parts=[
                    ir.ToolResultPart(tool_use_id="call_1", content="found"),
                ]),
            ],
            tools=[
                ir.Tool(
                    name="lookup", description="find",
                    parameters_json_schema={
                        "type": "object",
                        "properties": {"q": {"type": "string"}},
                    },
                ),
            ],
            tool_choice=ir.ToolChoiceNamed(name="lookup"),
            gen_params=ir.GenParams(
                temperature=0.3, top_p=0.8, max_tokens=200, stop=["END"],
                seed=11, parallel_tool_calls=False,
                reasoning_effort="high",
            ),
            stream=True,
            stream_options_include_usage=True,
            extras={"user": "u1"},
        )

    def simple() -> ir.Request:
        return ir.Request(
            model="m",
            messages=[ir.Message(role="user", parts=[ir.TextPart("hello")])],
            gen_params=ir.GenParams(
                temperature=0.0, max_tokens=16,
                response_format=ir.ResponseFormat(
                    type="json_schema",
                    json_schema={"type": "object", "properties": {"a": {"type": "string"}}},
                    name="out", strict=True,
                ),
                disable_parallel_tool_use=True,
            ),
        )

    return [_canon_request(base()), _canon_request(simple())]


def _provider_cases() -> list[dict[str, Any]]:
    requests = _provider_requests()
    provider_specs = [
        ("openai", "gpt-x", {"provider_type": "openai"}, "gpt-x"),
        ("openai-compatible", "m", {"provider_type": "openai-compatible"}, "m"),
        ("anthropic", "claude-x", {}, "claude-x"),
        ("gemini", "gemini-x", {}, "gemini-x"),
        ("openrouter", "vendor/model", {"provider_type": "openrouter"}, "vendor/model"),
        ("nvidia-nim", "nim-x", {"provider_type": "nvidia-nim"}, "nim-x"),
        ("bai", "bai-x", {"provider_type": "bai"}, "bai-x"),
        ("ifm", "ifm-x", {"provider_type": "ifm"}, "ifm-x"),
        ("hermes", "hermes-x", {}, "hermes-x"),
        ("opencode", "opencode/gpt-x", {"provider_type": "opencode"}, "opencode/gpt-x"),
    ]
    cases: list[dict[str, Any]] = []
    for ptype, model_id, dep_params, _ in provider_specs:
        inputs = []
        expects = []
        for i, req_json in enumerate(requests):
            inputs.append({
                "provider_type": ptype,
                "model_id": model_id,
                "deployment_params": dep_params,
                "request": req_json,
            })
            def _call(pt: str = ptype, mid: str = model_id,
                      dp: dict[str, Any] = dep_params, rq: dict[str, Any] = req_json) -> Any:
                adapter = provider_registry.fresh_adapter(pt)
                return adapter.encode_request(parse_request(rq), mid, copy.deepcopy(dp))
            expects.append(_safe_call(_call))
        cases.append({
            "name": f"provider_encode:{ptype}",
            "provider_type": ptype,
            "inputs": inputs,
            "expect": expects,
        })
    return cases


def build() -> dict[str, Any]:
    return {
        "_comment": (
            "Golden wire-codec and provider-encode vectors. Python is the source "
            "of truth; regenerate with scripts/gen_wire_conformance.py. Asserted "
            "by tests/test_wire_conformance.py, "
            "wiwi-rust/crates/wiwi-wire/tests/conformance.rs, and "
            "wiwi-rust/crates/wiwi-providers/tests/conformance.rs."
        ),
        "cases": (
            _decode_cases()
            + _encode_cases()
            + _error_cases()
            + _stream_cases()
            + _provider_cases()
        ),
    }


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Regenerate the wire conformance fixture.")
    ap.add_argument("--check", action="store_true",
                    help="exit 1 when the fixture is stale instead of writing it")
    args = ap.parse_args(argv)

    payload = build()
    text = json.dumps(payload, indent=2, sort_keys=True) + "\n"
    from pathlib import Path

    fixture = Path(FIXTURE)
    if args.check:
        current = fixture.read_text() if fixture.exists() else ""
        if current != text:
            print(f"{FIXTURE} is stale; rerun without --check", file=sys.stderr)
            return 1
        print(f"{FIXTURE} is current ({len(payload['cases'])} cases)")
        return 0

    fixture.parent.mkdir(parents=True, exist_ok=True)
    fixture.write_text(text)
    n = len(payload["cases"])
    vectors = sum(len(c["inputs"]) for c in payload["cases"])
    print(f"wrote {FIXTURE} - {n} cases, {vectors} vectors")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

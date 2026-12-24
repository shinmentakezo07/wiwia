"""OpenAI Chat Completions wire codec: decode requests to IR, encode responses/streams."""

from __future__ import annotations

import time
from collections import deque
from typing import Any

import orjson
import structlog

from wiwi.core.context import RequestContext
from wiwi.ir import translation as tr
from wiwi.ir import types as ir
from wiwi.streaming import deltas as dl
from wiwi.streaming.machine import explain_encoder
from wiwi.streaming.sse import sse_frame

# Cap on prose buffered while a tool call is open (AUDIT #594). Same bound and
# same overflow policy as the sibling encoders: a model that narrates around a
# call must not grow this without limit, and the newest content is the one
# worth keeping.
MAX_DEFERRED_CHARS = 256 * 1024

log = structlog.get_logger("wiwi.wire.openai_chat")


class DialectError(ValueError):
    pass


def _str_or_empty(raw: Any) -> str:
    """Coerce a decoded text field to ``str``, mapping junk to ``""``.

    ``TextPart.text`` is typed ``str`` and every downstream consumer
    concatenates it: the streaming fallback estimator's ``" ".join`` raises
    TypeError on an int, which surfaces as an ``internal gateway error`` 500
    *after* the upstream was billed (AUDIT #184). Mirrors the coercion
    ``anthropic_messages.py`` already applies to its text blocks.
    """
    return raw if isinstance(raw, str) else ""


def _legacy_call_id(name: str) -> str:
    """Deterministic synthetic call id for the legacy ``functions`` protocol.

    The pre-2023 shape carries no call id on either side of the pair — the
    assistant turn has ``function_call: {name, arguments}`` and the reply has
    ``role: "function", name: <same>``. The IR (and every adapter) requires an
    id, so derive one from the function name: the same name on both sides then
    pairs, which is exactly the association the legacy wire encodes.
    """
    return f"call_legacy_{name}"


def _max_token_cap(body: dict) -> int | None:
    """Resolve the output-token cap, preferring ``max_tokens``.

    ``max_completion_tokens`` is the newer alias, but ``max_tokens`` still wins
    when it carries a *usable* value — including ``0``, which is a real cap and
    must not fall through (UPDATE.md §6.2).

    The subtlety is that presence and usability differ. Selecting on
    ``is not None`` picks the key first and then lets ``coerce_int`` return
    ``None`` for a non-numeric value, which used to discard a perfectly good
    ``max_completion_tokens`` sitting right beside it. Resolve to an int first,
    and only consult the alias when the result is genuinely ``None``. An
    integer out of range raises here (``tr.check_output_cap``, AUDIT #629).
    """
    primary = tr.wire_output_cap(body.get("max_tokens"), "max_tokens")
    if primary is not None:
        return primary
    return tr.wire_output_cap(body.get("max_completion_tokens"), "max_completion_tokens")


def _stop_list(raw: Any) -> list[str]:
    """Normalize a decoded ``stop`` field to the ``list[str]`` the IR types.

    ``GenParams.stop`` is typed ``list[str]``, but ``(body.get("stop") or [])``
    passed any truthy non-list straight through — ``{"stop": true}`` became
    ``stop=True`` and was forwarded to the upstream, which 400s with an error
    naming nothing the caller sent (AUDIT #185). Mirrors the Anthropic codec's
    filter, including its treatment of a bare string as ONE sequence rather
    than one per character; non-string items inside a list are dropped
    (AUDIT #127).
    """
    if isinstance(raw, str):
        return [raw]
    if isinstance(raw, list):
        return [s for s in raw if isinstance(s, str)]
    return []


def decode_request(body: dict[str, Any]) -> ir.Request:
    if not isinstance(body.get("model"), str) or not body["model"]:
        msg = "'model' is required"
        raise DialectError(msg)
    if body.get("n") not in (None, 1):
        msg = "'n' must be 1 (multiple choices unsupported)"
        raise DialectError(msg)
    messages = []
    raw_messages = body.get("messages")
    if raw_messages is not None and not isinstance(raw_messages, list):
        # A non-list `messages` (a string, a dict, a number) is not iterable
        # the way the loop below needs: `for m in "abc"` walks characters and
        # `for m in 7` raises TypeError, which run_chat_like does not catch —
        # an HTTP 500 for a plainly malformed body. Reject it as a client
        # error so it reaches the 400 path.
        msg = "'messages' must be a list"
        raise DialectError(msg)
    for m in raw_messages or []:
        if not isinstance(m, dict):
            log.debug("openai_chat_malformed_message_skipped")
            continue  # malformed entry: skip rather than 500 on .get
        role = m.get("role", "user")
        if role == "developer":
            # OpenAI's newer name for system-level instructions; unify so
            # non-OpenAI upstreams fold it into the system prompt once.
            role = "system"
        if role == "function":
            # Legacy tool-RESULT role (the pre-``tools`` protocol pairs it
            # with ``functions``/``function_call``). Without this it fell
            # through the unknown-role guard below and became a ``user``
            # message: the result reached the model as ordinary chat text and
            # the call it answered stayed unanswered.
            role = "tool"
        if role not in ("system", "user", "assistant", "tool"):
            # A non-string role (7, ["user"], {"a": 1}, null) has no wire
            # representation, and it was forwarded upstream verbatim — the
            # ``# type: ignore[arg-type]`` on the append below is the tell.
            # The upstream then 400s with an error naming nothing the caller
            # sent (AUDIT #166). Coerce to the known role set, defaulting to
            # "user", exactly as anthropic_messages.py's ``normalized`` line
            # does.
            role = "user"
        content = m.get("content")
        parts: list[ir.Part] = []
        raw_tool_calls = m.get("tool_calls")
        tool_calls = [tc for tc in raw_tool_calls if isinstance(tc, dict)] \
            if isinstance(raw_tool_calls, list) else []
        if role == "assistant" and not tool_calls:
            # Legacy single-call protocol: ``function_call`` replaces
            # ``tool_calls`` and carries no id. Synthesize the deterministic id
            # so the paired ``role:"function"`` reply answers this call.
            legacy_fc = m.get("function_call")
            if (isinstance(legacy_fc, dict)
                    and isinstance(legacy_fc.get("name"), str)
                    and legacy_fc["name"]):
                tool_calls = [{"id": _legacy_call_id(legacy_fc["name"]),
                               "function": legacy_fc}]
        if role != "assistant":
            # ``tool_calls`` is an assistant-only field. A user/system/tool
            # message carrying one (malformed or shared-template junk) must
            # not become a ToolUsePart in that role: adapters would emit a
            # tool_use block inside a user turn, which Anthropic rejects.
            tool_calls = []
        if isinstance(content, str):
            parts.append(ir.TextPart(content))
        elif isinstance(content, list):
            for c in content:
                if not isinstance(c, dict):
                    log.debug("openai_chat_unsupported_content_block",
                              block_type=None, reason="malformed")
                    continue  # malformed item: skip rather than 500 on .get
                ctype = c.get("type")
                if ctype == "text":
                    raw_text = c.get("text", "")
                    parts.append(ir.TextPart(
                        raw_text if isinstance(raw_text, str) else ""))
                elif ctype == "image_url":
                    ia_img = c.get("image_url")
                    url = (ia_img.get("url", "") if isinstance(ia_img, dict) else "")
                    if not isinstance(url, str):
                        # A non-string url (7, null, a nested dict) has no
                        # .startswith: skip the block like the malformed-item
                        # guard above, rather than 500 the whole request.
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type="image_url", reason="malformed")
                        continue
                    if url.startswith("data:"):
                        header, _, b64 = url.partition(",")
                        if not b64:
                            # Empty data URL payload is not an image: it used
                            # to reach the upstream as ``"data": ""`` (the
                            # AUDIT #168 class, fixed on the other codecs).
                            log.debug("openai_chat_unsupported_content_block",
                                      block_type="image_url",
                                      reason="empty_data_url")
                            continue
                        mime = header[5:].split(";")[0] or "image/png"
                        parts.append(ir.ImagePart(b64=b64, mime=mime))
                    elif url:
                        parts.append(ir.ImagePart(url=url))
                    else:
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type="image_url", reason="empty_url")
                elif ctype == "input_audio":
                    ia = c.get("input_audio")
                    # The payload must be a non-empty STRING. A truthy
                    # non-string (5, a dict, a list) used to be forwarded
                    # verbatim — ``AudioPart(b64=5)`` — and the adapter
                    # serialized it into the upstream body, which 400s naming
                    # nothing the caller sent. Mirror the Responses twin's
                    # guard: drop the block rather than pass it on.
                    data = ia.get("data") if isinstance(ia, dict) else None
                    if isinstance(data, str) and data:
                        fmt = ia.get("format")
                        parts.append(ir.AudioPart(
                            b64=data,
                            mime=f"audio/{fmt if isinstance(fmt, str) and fmt else 'wav'}"))
                    else:
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type="input_audio", reason="malformed")
                elif ctype == "refusal":
                    # A content-filter refusal item: the text the model
                    # actually returned. Dropping it emptied the turn on
                    # replay (round 213).
                    rtxt = c.get("refusal")
                    if isinstance(rtxt, str) and rtxt:
                        parts.append(ir.TextPart(rtxt))
                elif ctype == "file":
                    # The Chat surface's own outbound document form (the
                    # OpenAI adapter emits ``{"type": "file", "file": {...}}``
                    # for DocumentPart) was unreadable inbound: a client
                    # sending one got the attachment silently dropped while
                    # our own responses carried it. file_data may be a data
                    # URL, a remote URL, or (files API) a bare file_id.
                    cf = c.get("file")
                    if not isinstance(cf, dict):
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type="file", reason="malformed")
                        continue
                    fid = cf.get("file_id")
                    if isinstance(fid, str) and fid:
                        # A Files-API reference is a DOCUMENT, matching what
                        # ``file_data`` decodes to just below. It used to
                        # decode to ImagePart, so a PDF file id re-encoded on
                        # an Anthropic upstream as an ``image`` block and was
                        # rejected; the two spellings of one block type
                        # disagreed.
                        parts.append(ir.DocumentPart(file_id=fid))
                        continue
                    fraw = cf.get("file_data")
                    if not isinstance(fraw, str) or not fraw:
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type="file", reason="no_payload")
                        continue
                    if fraw.startswith("data:"):
                        header, _, b64 = fraw.partition(",")
                        if b64:
                            parts.append(ir.DocumentPart(
                                b64=b64,
                                mime=header[5:].split(";")[0]
                                or "application/pdf"))
                        else:
                            log.debug("openai_chat_unsupported_content_block",
                                      block_type="file",
                                      reason="empty_data_url")
                    else:
                        parts.append(ir.DocumentPart(url=fraw))
                else:
                    # Unknown content block type: dropped before, with no
                    # trace. Log it (debug, like the Responses codec's
                    # ``responses_unsupported_content_block``) so a future
                    # wire addition is visible instead of silently missing.
                    log.debug("openai_chat_unsupported_content_block",
                              block_type=ctype)
        if role == "assistant":
            # ``message.refusal`` is the message-level spelling of the same
            # content-filter text (arrives with ``content: null``). It is
            # model history: without it the replayed turn reached the
            # upstream empty. Assistant-only — a ``refusal`` key on a user
            # message is not history the model produced.
            mref = m.get("refusal")
            if isinstance(mref, str) and mref:
                parts.append(ir.TextPart(mref))
        # Reasoning models (o1/o3, DeepSeek-R1, etc.) emit a separate
        # reasoning_content field on assistant messages. Lift it into a
        # ThinkingPart so the IR carries the thinking context forward —
        # without this, Anthropic extended-thinking breaks across turns when
        # a Claude-Code-via-OpenAI-shape client echoes prior assistant
        # messages with reasoning_content set.
        #
        # IMPORTANT: must come BEFORE the tool_calls loop below. The Anthropic
        # API requires the final assistant turn of a thinking-enabled request
        # to begin with a thinking block, and the IR's parts order is what
        # anthropic_adapter.encode_request iterates in. If ThinkingPart is
        # appended after ToolUsePart, Anthropic rejects the request.
        if role == "assistant":
            rc = m.get("reasoning_content")
            if isinstance(rc, str) and rc:
                # Must be the FIRST part: Anthropic extended-thinking requires
                # the final assistant turn to begin with a thinking block.
                parts.insert(0, ir.ThinkingPart(text=rc))
        for tc in tool_calls:
            fn = tc.get("function")
            if not isinstance(fn, dict):
                log.debug("openai_chat_malformed_tool_call_skipped")
                continue  # malformed tool_call: skip rather than 500 on .get
            raw_args = fn.get("arguments")
            if isinstance(raw_args, dict):
                # Some OpenAI-compatible gateways emit the arguments as a
                # JSON OBJECT, not the spec's string. orjson.loads would raise
                # TypeError (not JSONDecodeError) — a gateway 500 on replayed
                # history. Use it directly.
                args = raw_args
                raw_args = orjson.dumps(raw_args).decode()
            else:
                if not isinstance(raw_args, str):
                    # A truthy scalar (`true`, `5`, `1.5`, `["a"]`) falls in
                    # here and `orjson.loads` raises TypeError — not
                    # JSONDecodeError — which the handler below does not
                    # catch, so the request 500'd (AUDIT #124). The Responses
                    # codec already defends this (`_load_args`); treat any
                    # non-string as unparseable args rather than crashing.
                    raw_args = ""
                raw_args = raw_args or "{}"
                try:
                    args = orjson.loads(raw_args)
                except ValueError:
                    from wiwi.streaming.partial_json import repair_to_object
                    args = repair_to_object(raw_args) or {}
                if not isinstance(args, dict):
                    # arguments like `"foo"` or `[]` parse fine but are not
                    # an object; ToolUsePart.args is typed dict.
                    args = {}
            call_id = tc.get("id")
            if not isinstance(call_id, str) or not call_id:
                # Mirror the tool-RESULT guard (AUDIT #331). Defaulting a
                # missing id to "" produced a ToolUsePart whose call can never
                # be answered: the result side rejects an empty call_id, so the
                # turn is permanently unpairable and the upstream receives a
                # nameless tool_use it 400s on (AUDIT #368).
                msg = "tool_call is missing 'id'"
                raise DialectError(msg)
            parts.append(ir.ToolUsePart(id=call_id,
                                        name=_str_or_empty(fn.get("name")),
                                        args=args, raw_args=raw_args))
        if role == "tool":
            # OpenAI spec: tool message content is a string. Defensively coerce
            # non-string payloads (None, lists, dicts) so downstream adapters
            # — which all type ToolResultPart.content as str — never receive a
            # list/dict that would be JSON-serialized into the wire body in a
            # way the upstream provider rejects.
            tool_images: list[ir.ImagePart] = []
            if content is None:
                tool_content: str = ""
            elif isinstance(content, str):
                tool_content = content
            elif isinstance(content, list):
                # Concatenate text blocks if present; fall back to str() for
                # any other shape. Common Anthropic-style list payloads are
                # not valid here, so this is a best-effort recovery.
                pieces = [b["text"] for b in content
                          if isinstance(b, dict) and b.get("type") == "text"
                          and isinstance(b.get("text"), str)]
                tool_content = "\n".join(pieces) if pieces else orjson.dumps(content).decode()
                # Multimodal tool results: collect image blocks (base64 data
                # URLs or remote URLs) so providers with native image support
                # can re-emit them.
                for b in content:
                    if not isinstance(b, dict):
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type=None, reason="malformed")
                        continue
                    if b.get("type") != "image_url":
                        continue
                    ia_img = b.get("image_url")
                    url = (ia_img.get("url", "") if isinstance(ia_img, dict) else "")
                    if not isinstance(url, str):
                        # `or {}` does not help a truthy string: a bare-string
                        # image_url reached .get and 500'd. Skip the block like
                        # the malformed-item guard above.
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type="image_url", reason="malformed")
                        continue
                    if url.startswith("data:"):
                        header, _, b64 = url.partition(",")
                        if not b64:
                            log.debug("openai_chat_unsupported_content_block",
                                      block_type="image_url",
                                      reason="empty_data_url")
                            continue
                        mime = header[5:].split(";")[0] or "image/png"
                        tool_images.append(ir.ImagePart(b64=b64, mime=mime))
                    elif url:
                        tool_images.append(ir.ImagePart(url=url))
                    else:
                        log.debug("openai_chat_unsupported_content_block",
                                  block_type="image_url", reason="empty_url")
            elif isinstance(content, dict):
                # A dict payload is JSON, not Python repr: ``str({...})``
                # produced ``{'a': 1}`` (single quotes) which is not valid JSON
                # and which the upstream/model read as garbage. Matches the
                # Rust port's ``py_str`` for objects.
                tool_content = orjson.dumps(content).decode()
            else:
                tool_content = str(content)
            # A tool message with no tool_call_id cannot be correlated to the
            # call it answers: upstream 400s, or worse, attaches the result
            # to the wrong call. Reject it here (AUDIT #331) rather than
            # substituting an empty placeholder id.
            raw_tool_call_id = m.get("tool_call_id")
            if not isinstance(raw_tool_call_id, str) or not raw_tool_call_id:
                # Legacy ``role:"function"`` replies carry ``name`` instead of
                # an id; ``_legacy_call_id`` is the same derivation the
                # assistant side used, so the pair still matches.
                legacy_name = m.get("name")
                if isinstance(legacy_name, str) and legacy_name:
                    raw_tool_call_id = _legacy_call_id(legacy_name)
            if not isinstance(raw_tool_call_id, str) or not raw_tool_call_id:
                msg = "tool message is missing 'tool_call_id'"
                raise DialectError(msg)
            parts = [ir.ToolResultPart(tool_use_id=raw_tool_call_id,
                                       content=tool_content,
                                       images=tool_images)]
        if not parts and role != "assistant":
            parts = [ir.TextPart("")]
        messages.append(ir.Message(role=role, parts=parts))

    tools: list[ir.Tool] = []
    raw_tools = body.get("tools")
    if raw_tools is not None and not isinstance(raw_tools, list):
        # Same class as `messages` above: a non-list tools value (7, "oops")
        # is either not iterable or iterates into junk, and the TypeError
        # escaped as a 500. Reject it on the 400 path.
        msg = "'tools' must be a list"
        raise DialectError(msg)
    # The pre-``tools`` protocol puts the function objects straight into
    # ``functions`` (no wrapper, no ``type``). Both lists are decoded into the
    # same IR tool set: dropping ``functions`` meant a legacy catalog reached
    # the model as nothing at all, with no warning anywhere.
    legacy_functions = body.get("functions")
    if legacy_functions is not None and not isinstance(legacy_functions, list):
        msg = "'functions' must be a list"
        raise DialectError(msg)
    tool_entries: list[dict] = [t for t in (raw_tools or []) if isinstance(t, dict)]
    tool_entries.extend({"type": "function", "function": f}
                        for f in (legacy_functions or []) if isinstance(f, dict))
    for t in tool_entries:
        ttype = t.get("type")
        if ttype is None:
            # A typeless entry is a function definition: ``tools`` may carry
            # the function object inline, and that used to be skipped whole.
            ttype = "function"
        if ttype != "function":
            log.debug("openai_chat_unsupported_tool_skipped",
                      tool_type=ttype if isinstance(ttype, str) else None)
            continue  # non-function (or malformed) entry: skip, don't crash
        fn = t.get("function")
        if not isinstance(fn, dict):
            # Typeless entry with the function object at the top level.
            fn = t if isinstance(t.get("name"), str) else None
        if not isinstance(fn, dict):
            log.debug("openai_chat_malformed_tool_skipped")
            continue
        raw_params = fn.get("parameters")
        raw_name = fn.get("name")
        raw_desc = fn.get("description")
        tools.append(ir.Tool(
            # An explicit JSON `null` passes `fn.get("name", "")` — the default
            # only covers a MISSING key — and the null was forwarded upstream,
            # where the provider 400s naming no offending block and the tool
            # stays invisible to the model (AUDIT #186). Same class as the
            # non-string case (AUDIT #184): coerce both at the boundary.
            name=(raw_name if isinstance(raw_name, str) else ""),
            description=(raw_desc if isinstance(raw_desc, str) else ""),
            # A non-dict schema ("oops") is stored verbatim otherwise, and the
            # stream pump's validate_tool_args then raises on it — cooling a
            # healthy deployment for a caller-controlled shape. Coerce to the
            # same empty-object default the missing-schema case already gets.
            parameters_json_schema=(raw_params if isinstance(raw_params, dict)
                                    else {"type": "object"}),
            strict=tr.wire_bool_opt(fn.get("strict")),
            # Chat Completions has no tool search, but a caller may still send
            # the flag (a shared tool catalog across surfaces). Decode it so a
            # later re-encode to a surface that DOES host tool search keeps it.
            defer_loading=fn.get("defer_loading")))
    tc_raw = body.get("tool_choice")
    tool_choice: ir.ToolChoice | None = None
    if tc_raw == "auto":
        tool_choice = ir.ToolChoiceAuto()
    elif tc_raw == "none":
        tool_choice = ir.ToolChoiceNone()
    elif tc_raw == "required":
        tool_choice = ir.ToolChoiceRequired()
    elif isinstance(tc_raw, dict) and tc_raw.get("type") in ("auto", "none", "required"):
        # The object spelling of a constraint (``{"type": "none"}``) — the
        # Responses and Anthropic surfaces ship this form, so a client that
        # shares a tool catalog across surfaces sends it here too. An
        # out-of-spec object spelling that decoded to ``None`` turned "no
        # tools" into "unconstrained" — the model called a tool the caller
        # forbade (round 194). The string forms above cover the documented
        # Chat wire; this keeps the dialect surfaces in step.
        _typed_tc = tc_raw.get("type")
        if _typed_tc == "auto":
            tool_choice = ir.ToolChoiceAuto()
        elif _typed_tc == "none":
            tool_choice = ir.ToolChoiceNone()
        else:
            tool_choice = ir.ToolChoiceRequired()
    elif isinstance(tc_raw, dict) and tc_raw.get("type") == "function":
        tc_fn = tc_raw.get("function")
        # A non-string (or explicit-null) name reaches ToolChoiceNamed.name,
        # typed str, and every adapter renders it straight onto the wire
        # (`{"function":{"name":null}}`) — the upstream 400 names nothing the
        # caller sent (AUDIT #184/#186). Same coercion as a MISSING name,
        # which already lands on "".
        tool_choice = (ir.ToolChoiceNamed(_str_or_empty(tc_fn.get("name")))
                       if isinstance(tc_fn, dict) else None)
    if tool_choice is None:
        # Legacy ``function_call`` is ``tool_choice`` in the old protocol:
        # ``"auto"|"none"`` or ``{"name": ...}``. Ignoring it let the model
        # answer freely (or call anything) while the caller believed the
        # choice was pinned.
        legacy_tc = body.get("function_call")
        if legacy_tc == "auto":
            tool_choice = ir.ToolChoiceAuto()
        elif legacy_tc == "none":
            tool_choice = ir.ToolChoiceNone()
        elif isinstance(legacy_tc, dict):
            tool_choice = ir.ToolChoiceNamed(
                _str_or_empty(legacy_tc.get("name")))

    # Coerce the sampling/count params the way max_tokens/top_k already are
    # (AUDIT #83 class): a typed-wrong temperature/top_p/seed/
    # parallel_tool_calls rode the IR verbatim and the upstream 400'd naming
    # nothing the caller sent. None-drop matches the sibling codecs.
    raw_ptc = body.get("parallel_tool_calls")
    g = ir.GenParams(
        temperature=tr.coerce_float(body.get("temperature")),
        top_p=tr.coerce_float(body.get("top_p")),
        max_tokens=_max_token_cap(body),
        stop=_stop_list(body.get("stop")),
        seed=ir.coerce_int(body.get("seed")),
        n=ir.coerce_int(body.get("n")) or 1,
        parallel_tool_calls=(raw_ptc if isinstance(raw_ptc, bool) else None),
        # OpenAI has no disable_parallel_tool_use; derive from parallel_tool_calls=False.
        # parallel_tool_calls=false means parallel is disabled → disable_parallel_tool_use=true.
        disable_parallel_tool_use=(True if raw_ptc is False else None),
        reasoning_effort=(body.get("reasoning_effort")
                          if isinstance(body.get("reasoning_effort"), str) else None),
        # Chat Completions has no ``top_k``, but the IR models it and the other
        # three codecs decode it. Leaving it out here sent the parameter into
        # ``Request.extras`` instead, where the OpenAI adapter's ``_STANDARD``
        # set does not include it — so it was dropped with no warning at all
        # (the adapter's warning fires only when the value reached
        # ``GenParams.top_k``). Same client parameter, silent on this surface
        # and caller-visible on the Anthropic and Responses ones.
        top_k=ir.coerce_int(body.get("top_k")),
    )
    rf = body.get("response_format")
    if isinstance(rf, dict) and rf.get("type") in ("json_object", "json_schema"):
        raw_js = rf.get("json_schema")
        # A non-dict json_schema ("abc") has no .get and 500'd; the Responses
        # twin of this was AUDIT #100. Treat it as an unnamed schema — the
        # provider renders one from `name`/`strict` alone.
        js = raw_js if isinstance(raw_js, dict) else {}
        # The INNER schema was unguarded (AUDIT #359): a junk value rode the
        # IR and re-encoded upstream verbatim — a 400 naming no field the
        # caller sent. Coerce like the sibling codecs' parameters_json_schema.
        raw_inner = js.get("schema")
        raw_inner_name = js.get("name")
        is_js = rf["type"] == "json_schema"
        g.response_format = ir.ResponseFormat(
            type=rf["type"],
            json_schema=((raw_inner if isinstance(raw_inner, dict)
                          else {"type": "object"}) if is_js else None),
            name=(raw_inner_name if isinstance(raw_inner_name, str) else None),
            strict=tr.wire_bool_opt(js.get("strict")))
    stream_opts = body.get("stream_options")
    if not isinstance(stream_opts, dict):
        stream_opts = {}
    return ir.Request(
        model=body["model"], messages=messages, tools=tools, tool_choice=tool_choice,
        gen_params=g, stream=tr.wire_bool(body.get("stream")),
        stream_options_include_usage=tr.wire_bool(stream_opts.get("include_usage")),
        extras=tr.drop_malformed(tr.carry_extras(body, _KNOWN_KEYS),
                                 _TYPED_PASSTHROUGH),
    )


# ``functions``/``function_call`` are the legacy spellings of
# ``tools``/``tool_choice`` and are decoded into them above — keeping them
# out of extras stops the openai adapter forwarding a second, conflicting
# tool declaration upstream (round 213).
_KNOWN_KEYS = {"model", "messages", "tools", "functions", "function_call",
               "tool_choice", "temperature", "top_p", "top_k", "max_tokens",
               "max_completion_tokens", "stop", "seed", "n", "stream",
               "stream_options", "response_format", "parallel_tool_calls",
               "reasoning_effort"}

# Fields the surface knows and forwards without modelling, each with the type
# the OpenAI wire defines for it (openai-python: ``chat.completion_create_params``).
# A value of the wrong type is dropped like a malformed modelled param
# (None-drop) instead of riding to the upstream verbatim, where it 400'd naming
# nothing the caller could find or was ignored by a lenient server (AUDIT
# #629). A well-typed value is carried as before. Only fields whose *absent*
# form is the wire's documented default are listed — see ``tr.drop_malformed``.
_TYPED_PASSTHROUGH = {
    "user": tr.wire_str,
    "service_tier": tr.wire_str,
    "safety_identifier": tr.wire_str,
    "prompt_cache_key": tr.wire_str,
    "prompt_cache_retention": tr.wire_str,
    "verbosity": tr.wire_str,
    "store": tr.wire_bool_ok,
    "logprobs": tr.wire_bool_ok,
    "top_logprobs": tr.wire_int,
    "frequency_penalty": tr.wire_number,
    "presence_penalty": tr.wire_number,
    "logit_bias": tr.wire_number_map,
    "metadata": tr.wire_str_map,
    "modalities": tr.wire_str_list,
    # ``prediction.content`` is a string OR an array of text parts, so only the
    # outer type is claimed.
    "prediction": tr.wire_object,
    "audio": tr.wire_object,
    "moderation": tr.wire_object,
    "prompt_cache_options": tr.wire_object,
    "web_search_options": tr.wire_object,
}


def encode_response(ctx: RequestContext, turn: ir.AssistantTurn, model: str,
                    req_id: str) -> dict[str, Any]:
    message: dict[str, Any] = {"role": "assistant",
                               "content": turn.text if turn.text else None}
    if turn.refusal:
        # Own slot, not content (AUDIT #618). The adapter mirrored the refusal
        # into text for refusal-less dialects; undo that mirror here only.
        message["refusal"] = turn.refusal
        if turn.text == turn.refusal:
            message["content"] = None
    # A1: provider-hosted builtin calls (web_search) are suppressed — the
    # client would otherwise try to execute a phantom function. Keyed on the
    # ``builtin`` flag rather than the tool name: a caller may legitimately
    # define a function tool called ``web_search``, and a name match deleted
    # that real call (AUDIT #156).
    tool_calls = [t for t in turn.tool_calls if t.builtin is None]
    if tool_calls:
        message["tool_calls"] = [
            {"id": t.id, "type": "function",
             "function": {"name": t.name,
                          # Never forward original truncated raw_args; ``args`` is
                          # the repaired/validated IR sent to the caller.
                          "arguments": orjson.dumps(t.args).decode()}}
            for t in tool_calls
        ]
    # Reasoning models emit a separate reasoning_content field; include it
    # when the provider returned thinking blocks so downstream clients that
    # look for reasoning_content (e.g. OpenAI-shaped clients) receive it.
    if turn.thinking:
        message["reasoning_content"] = "".join(t.text for t in turn.thinking)
    u = turn.usage
    # Usage convention re-base: OpenAI totals the prompt INCLUDING cached
    # tokens, but an Anthropic-shaped upstream reports input_tokens EXCLUSIVE
    # of cache reads (cached_in_prompt=False). Emitting that verbatim made an
    # OpenAI client's uncached = prompt - cached go negative and its total
    # wrong by exactly the cached amount — the exact convention fact the IR
    # field exists to carry (ir/types.py Usage.cached_in_prompt).
    prompt_incl = tr.inclusive_prompt(u.prompt_tokens, u.cached_tokens,
                                      u.cached_in_prompt)
    usage = {
        "prompt_tokens": prompt_incl, "completion_tokens": u.completion_tokens,
        "total_tokens": prompt_incl + u.completion_tokens,
        "prompt_tokens_details": {"cached_tokens": u.cached_tokens},
        "completion_tokens_details": {"reasoning_tokens": u.reasoning_tokens},
    }
    fr = tr.ir_to_openai_finish(turn.stop_reason)
    # A1 downgrade guard: tool_calls finish with every call suppressed is wrong.
    if fr == "tool_calls" and not tool_calls:
        fr = "stop"
    choice: dict[str, Any] = {"index": 0, "message": message, "finish_reason": fr}
    # Per-token logprobs (AUDIT #326). The upstream computed and billed them
    # because the client asked; until now no encoder emitted them, so the
    # caller paid for a feature it never received. Emitted only when the
    # upstream actually returned them, so a response never grows a phantom
    # field.
    if turn.logprobs is not None:
        choice["logprobs"] = turn.logprobs
    # The matched stop sequence (AUDIT #497). OpenAI's ``finish_reason``
    # vocabulary has no "stop_sequence" value, so the information used to
    # stop at the IR boundary: the caller learned that the turn stopped but
    # never WHICH caller-supplied sequence fired. It rides on the choice
    # next to the finish_reason that describes it.
    if turn.stop_sequence:
        choice["stop_sequence"] = turn.stop_sequence
    return {
        "id": f"chatcmpl-{req_id}", "object": "chat.completion",
        "created": int(time.time()), "model": model,
        "choices": [choice],
        "usage": usage,
    }


class ChatStreamEncoder:
    """IR deltas -> chat.completion.chunk frames (docs/CORE.md §7.2 fsm_chat)."""

    def __init__(self, model: str, req_id: str, include_usage: bool = False):
        self.model = model
        self.req_id = req_id
        # OpenAI semantics: usage rides only in a final chunk with an EMPTY
        # choices array, and only when the client asked for it via
        # stream_options.include_usage (G4).
        self._include_usage = include_usage
        # The matched stop sequence from Finish (AUDIT #497); None until one
        # arrives, and only emitted alongside a "stop" finish.
        self._stop_seq: str | None = None
        self._usage: dl.UsageFinal | None = None
        self._stop: str = "stop"
        # A1 stop_reason guard: a builtin tool call was suppressed (so the
        # provider's tool_call finish may no longer have a call behind it).
        self._suppressed_builtin = False
        # Any real (non-builtin) tool_calls frame emitted?
        self._saw_tool_calls = False
        # Tool indices that emitted a real Open, so an ArgsDelta can be
        # routed to the frame that opened it.
        self._tool_indices: set[int] = set()
        # Indices whose Open was a suppressed builtin. Tracked explicitly so
        # that call's ArgsDelta/Close is dropped by intent, not by the
        # incidental fact that no Open registered the index (they are the same
        # condition as a contract-illegal ArgsDelta today; see the feed arm).
        self._suppressed_indices: set[int] = set()
        # Real (client-visible) calls that are OPEN. Parallel siblings open
        # together and may close out of order, so one "current tool" field is
        # not enough: the set is what decides whether prose may be emitted
        # (AUDIT #594). Builtins never enter it — their Open was suppressed, so
        # no client-side call exists to hold text back.
        self._open_calls: set[int] = set()
        # Prose (text/thinking) that arrived while a sibling call was still
        # open, held as (kind, text) and emitted once the LAST one closes. Both
        # sibling encoders do this (Anthropic since #156, Responses since #367);
        # this surface was the one that emitted text between two tool_calls
        # fragments, which a client reads as a call that already returned.
        self._deferred: deque[tuple[str, str]] = deque()
        self._deferred_chars = 0
        # Chunk skeleton built once: id/object/created/model never change for
        # the life of the stream, so only `choices[0]` is mutated per delta
        # instead of re-allocating the whole chunk dict on every token.
        self._chunk: dict[str, Any] = {
            "id": f"chatcmpl-{req_id}", "object": "chat.completion.chunk",
            "created": int(time.time()), "model": model,
            "choices": [{"index": 0, "delta": None, "finish_reason": None}],
        }
        self._choice = self._chunk["choices"][0]

    def _shell(self, delta: dict[str, Any], finish: str | None = None) -> bytes:
        self._choice["delta"] = delta
        self._choice["finish_reason"] = finish
        self._chunk.pop("usage", None)
        # The choice dict is reused across frames, so a logprobs key set by
        # the LogprobsDelta arm would ride along on every later frame —
        # telling the caller the same logprobs apply to a different token.
        # Each logprobs frame carries its own, so the key is per-frame.
        self._choice.pop("logprobs", None)
        return sse_frame("", orjson.dumps(self._chunk))

    def _defer(self, kind: str, text: str) -> None:
        """Buffer prose that arrived while a tool call was open.

        Capped like the sibling encoders' buffers: evict from the front so the
        newest content survives, trimming the boundary entry from its head. A
        provider that streams a very long preamble around a tool call must not
        be able to grow this without limit (the #219 class).
        """
        self._deferred.append((kind, text))
        total = self._deferred_chars + len(text)
        while total > MAX_DEFERRED_CHARS and self._deferred:
            k, t = self._deferred.popleft()
            total -= len(t)
            if total < MAX_DEFERRED_CHARS:
                keep = MAX_DEFERRED_CHARS - total
                if keep > 0 and t:
                    self._deferred.appendleft((k, t[-keep:]))
                    total += keep
                break
        self._deferred_chars = total

    def _flush_deferred(self) -> bytes:
        """Emit the buffered prose, oldest first, in its original order.

        One frame per entry keeps the chunk granularity the client would have
        seen without a concurrent tool call, and pairs each kind with the delta
        key that carries it.
        """
        if not self._deferred:
            return b""
        out = []
        for kind, text in self._deferred:
            key = "reasoning_content" if kind == "thinking" else "content"
            out.append(self._shell({key: text}))
        self._deferred.clear()
        self._deferred_chars = 0
        return b"".join(out)

    def feed(self, d: dl.IRStreamDelta) -> bytes | None:
        if isinstance(d, dl.StreamStart):
            return self._shell({"role": "assistant", "content": ""})
        if isinstance(d, dl.LogprobsDelta):
            # Per-token logprobs ride the CHOICE, not the delta — that is
            # where OpenAI puts them, and where a caller reads them
            # (AUDIT #326). The delta carries an empty ``delta`` object so
            # the frame stays a well-formed chunk.
            if not d.logprobs:
                return None
            self._choice["delta"] = {}
            self._choice["finish_reason"] = None
            self._choice["logprobs"] = d.logprobs
            self._chunk.pop("usage", None)
            return sse_frame("", orjson.dumps(self._chunk))
        if isinstance(d, dl.TextDelta):
            if self._open_calls:
                self._defer("text", d.text)
                return None
            return self._shell({"content": d.text})
        if isinstance(d, dl.ThinkingDelta):
            if not d.text:
                return None  # signature-only delta: no content to emit
            if self._open_calls:
                self._defer("thinking", d.text)
                return None
            return self._shell({"reasoning_content": d.text})
        if isinstance(d, dl.ToolCallOpen):
            # A1: provider-hosted builtin calls (web_search) are suppressed —
            # a function tool_calls frame would invite the client to execute
            # a phantom function.
            if d.builtin is not None:
                self._suppressed_builtin = True
                # Record the index EXPLICITLY rather than relying on its
                # absence from _tool_indices. The old code suppressed the
                # paired ArgsDelta only because no Open had registered that
                # index; that is the same condition as "contract-illegal
                # ArgsDelta", so a future change to either rule would silently
                # start leaking a builtin's arguments as a function frame
                # (AUDIT #156, the builtin-suppression work). The other two
                # surfaces track their hosted calls explicitly; this matches
                # them.
                self._suppressed_indices.add(d.index)
                return None
            self._tool_indices.add(d.index)
            self._open_calls.add(d.index)
            # `id` must be a string; some providers return integer ids.
            tool_id = d.id if isinstance(d.id, str) else str(d.id)
            self._saw_tool_calls = True
            return self._shell({"tool_calls": [{
                "index": d.index, "id": tool_id, "type": "function",
                "function": {"name": d.name, "arguments": ""}}]})
        if isinstance(d, dl.ToolCallArgsDelta):
            if d.index in self._suppressed_indices:
                return None  # a hosted call's args never reach the client
            if d.index not in self._tool_indices:
                # ArgsDelta with no preceding Open: contract-illegal; drop
                # rather than emit a phantom args-only frame.
                return None
            return self._shell({"tool_calls": [{
                "index": d.index, "function": {"arguments": d.args_fragment}}]})
        if isinstance(d, dl.ToolCallClose):
            self._suppressed_indices.discard(d.index)
            if d.index in self._open_calls:
                self._open_calls.discard(d.index)
                # Deferred prose is safe only once NO sibling is still open:
                # emitting it between two calls leaves one call half-delivered.
                if not self._open_calls:
                    return self._flush_deferred()
            return None
        if isinstance(d, dl.UsageFinal):
            self._usage = d
            return None  # emitted with the Finish frame
        if isinstance(d, dl.Finish):
            self._stop = d.stop_reason
            # The matched stop sequence rides the IR Finish (the sync twin
            # emits it on the choice, AUDIT #497); dropping it here told a
            # streaming client the turn stopped but never WHICH caller
            # sequence fired.
            self._stop_seq = d.stop_sequence
            # Tool-turn validity (ir/translation.tool_call_finish_is_valid):
            # a tool_call finish is legal only when a function tool_calls
            # frame actually reached the client. The old guard fired only
            # when a builtin had been suppressed, so an upstream reporting a
            # tool stop with no tool deltas (e.g. the Anthropic spelling
            # ``tool_use``, newly decoded by normalize_finish_reason) passed
            # through and the client got finish_reason "tool_calls" with an
            # empty array — a turn it can neither run nor complete
            # (AUDIT #271). The non-streaming encoder on this surface guards
            # unconditionally; this now matches it.
            if not tr.tool_call_finish_is_valid(
                    self._stop,
                    emitted_calls=1 if self._saw_tool_calls else 0):
                self._stop = "stop"
                # The downgrade fires HERE first: null the sequence now or
                # final_frame's re-check sees an already-"stop" reason and
                # forwards the stale sequence (the Anthropic twin nulls at
                # its single guard site for the same reason).
                self._stop_seq = None
            return None  # final_frame() emits finish_reason + usage together
        if isinstance(d, dl.StreamEnd):
            return None  # [DONE] is emitted by the caller after final_frame()
        if isinstance(d, dl.StreamError):
            # error frame only: connection close terminates the stream, same
            # as the anthropic/responses encoders — [DONE] would imply success.
            # The type is NOT a constant: StreamError carries the vendor's own
            # type / the status the gateway observed / the failure kind so a
            # mid-stream frame keeps the classification the caller retries on,
            # and the sync ``error_body`` on this surface renders the same
            # etype verbatim. Hardcoding ``api_error`` here told an OpenAI
            # client nothing about a 429/529/timeout that Claude Code was
            # being told about for the identical failure (AUDIT #478).
            etype = dl.stream_error_type(d)
            err = {"error": {"message": d.message, "type": etype, "code": etype}}
            return sse_frame("", orjson.dumps(err))
        return None

    def explain(self) -> str:
        """Stable one-line state summary (see streaming.machine.explain_encoder).

        Tests and logs can read this instead of the private attributes, so a
        rename of _open_calls/_deferred cannot break an unrelated assertion.
        """
        return explain_encoder(
            None, self._open_calls, len(self._deferred),
            self._deferred_chars, len(self._tool_indices),
            self._usage is not None)

    def final_frame(self, usage: dl.UsageFinal | None = None,
                    stop: str | None = None) -> bytes:
        u = usage or getattr(self, "_usage", None) or dl.UsageFinal()
        # Prose still buffered here means the stream ended while a tool call was
        # open (an adapter may finish the turn without ever sending the last
        # Close). `final_frame` is the guaranteed drain point — the Anthropic
        # encoder flushes its deferred buffer here too — so emit the buffer
        # BEFORE the finish chunk rather than losing the model's own words.
        # Open calls are closed implicitly by the turn ending, so the buffer is
        # safe to emit now (AUDIT #594).
        pending = self._flush_deferred()
        stop = stop or getattr(self, "_stop", "stop")
        # Authoritative tool-turn guard. `stop` may be supplied by the caller
        # (a failover/resume path rebuilds the frame from state that never
        # went through feed(Finish)), so the check cannot live only in feed:
        # consulting the predicate here covers every path to the finish chunk
        # (AUDIT #271).
        if not tr.tool_call_finish_is_valid(
                stop, emitted_calls=1 if self._saw_tool_calls else 0):
            stop = "stop"
            # A downgraded tool turn never matched a caller sequence either;
            # leaving it set made a stop_sequence-branching client see a
            # spurious match (mirror of the Anthropic encoder's
            # null-on-downgrade, AUDIT #156).
            self._stop_seq = None
        fr = tr.ir_to_openai_finish(stop)
        # The matched stop sequence (sync twin: AUDIT #497). Meaningful only
        # alongside the stop finish it describes.
        stop_seq = self._stop_seq if fr == "stop" else None
        out = pending + self._shell({}, finish=fr)
        if stop_seq:
            # Re-base onto `out`: a plain reassignment silently dropped the
            # buffered prose emitted just above.
            self._choice["stop_sequence"] = stop_seq
            out += sse_frame("", orjson.dumps(self._chunk))
        if self._include_usage:
            # OpenAI semantics: usage arrives in a final chunk carrying an
            # EMPTY choices array (after the finish_reason chunk), not in the
            # finish_reason chunk itself.
            self._choice["delta"] = None
            self._choice["finish_reason"] = None
            self._chunk["choices"] = []
            # Usage convention re-base (the sync twin's rule): OpenAI totals
            # the prompt INCLUDING cached tokens, but an Anthropic-shaped
            # upstream reports input_tokens EXCLUSIVE of cache reads
            # (cached_in_prompt=False) — emitting that verbatim made an
            # OpenAI client's uncached = prompt - cached go negative and its
            # total wrong by exactly the cached amount.
            prompt_incl = tr.inclusive_prompt(u.prompt, u.cached,
                                              u.cached_in_prompt)
            out += sse_frame("", orjson.dumps({
                **self._chunk,
                "usage": {
                    "prompt_tokens": prompt_incl,
                    "completion_tokens": u.output,
                    "total_tokens": prompt_incl + u.output,
                    "prompt_tokens_details": {"cached_tokens": u.cached},
                    "completion_tokens_details": {"reasoning_tokens": u.reasoning},
                }}))
        return out


def error_body(status: int, etype: str, message: str) -> dict[str, Any]:
    return {"error": {"message": message, "type": etype, "code": etype}}

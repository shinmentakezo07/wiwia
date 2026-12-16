"""Anthropic adapter: Messages API encode/decode incl. SSE event folding."""

from __future__ import annotations

import contextlib
import json
from typing import Any

import orjson
import structlog

from wiwi.ir import builtin_tools as bt
from wiwi.ir import types as ir
from wiwi.providers.base import (
    ProviderKeyRef,
    WarningMixin,
    as_dict,
    as_list,
    as_str,
    unhonoured_platform_params,
)
from wiwi.streaming import deltas as dl

log = structlog.get_logger("wiwi.anthropic_adapter")


def _token_count(value: Any) -> int:
    """A usage counter as the ``int`` the IR/deltas require.

    ``.get(k, 0)`` defaults only a *missing* key: a JSON ``null`` (or any
    typed-wrong value) passed straight through, and the poisoned count reached
    ``core/gateway.py``'s ``u.prompt + u.output`` and ``u.cached > 0`` — both
    of which raise, mid-stream, after the client already had a 200 (AUDIT
    #194). A ``bool`` is not a token count, so ``ir.coerce_int``'s rejection
    is kept.
    """
    return ir.coerce_int(value) or 0

DEFAULT_MAX_TOKENS = 4096
MIN_THINKING_BUDGET = 1024  # Anthropic API minimum for budget_tokens

# Prompt-cache breakpoint injection (opt-in via the ``prompt_cache``
# deployment param). Anthropic's minimum cacheable prefix is model-dependent
# (512 for the newest Opus/Fable/Mythos tiers, 1024 for Sonnet 4.x/4.5/4.6,
# 4096 for Opus 4.5/4.6 and Haiku 4.5). Below the minimum the API silently
# does NOT cache, so marking a short prefix is a write that will never be
# read. 1024 is the conservative common denominator: it is the *lowest*
# threshold that still covers most Sonnet/Opus deployments without marking
# prefixes that cannot possibly be cached on Haiku or Opus 4.5/4.6.
DEFAULT_PROMPT_CACHE_MIN_TOKENS = 1024

# Anthropic 2026 top-level params the wire codec captures into req.extras;
# safe to forward verbatim to the Messages API (mirrors openai_adapter's
# _STANDARD under drop_params=True).
_ANTHROPIC_STANDARD = {
    "service_tier", "speed", "metadata", "mcp_servers", "container",
    "context_management", "fallbacks", "cache_control",
}

# Anthropic stop_reason -> IR StopReason. Only ``end_turn`` is a true "the model
# finished"; the rest carry information a client acts on. Collapsing
# ``pause_turn`` (a provider-hosted tool loop is mid-flight; re-send to
# continue), ``stop_sequence`` (which caller-supplied sequence fired) and
# ``model_context_window_exceeded`` (an overflow, not a completion) into
# ``stop`` made Claude Code end server-tool turns early and left auto-compact
# unable to see an overflow (AUDIT #156).
# The exact inverse of ``_STOP_REASON_OUT`` in ``wiwi/wire/anthropic_messages.py``
# — both directions must agree, or a reason survives the outbound trip and
# comes back as a different one. The OpenAI-vocabulary counterpart is
# ``normalize_finish_reason`` in ``wiwi/ir/translation.py``.
_STOP_REASON_IN: dict[str, str] = {
    "end_turn": "stop",
    "max_tokens": "length",
    "tool_use": "tool_call",
    "stop_sequence": "stop_sequence",
    "refusal": "content_filter",
    "pause_turn": "pause_turn",
    "model_context_window_exceeded": "context_window_exceeded",
    "compaction": "compaction",
}


def _system_blocks_or_text(messages: list[ir.Message]) -> str | list[dict[str, Any]] | None:
    """System prompt for the Messages API. Preserves cache_control by emitting
    block form when any part carries it (this is what enables Anthropic prompt
    caching); plain string otherwise.

    Only LEADING system messages are hoisted: a ``system`` entry that follows a
    user/assistant turn is a mid-conversation system message, which the API
    accepts inside ``messages`` and whose position matters to the cache prefix.

    Empty text blocks are dropped. Anthropic rejects them ("text content blocks
    must be non-empty"), and a client may legitimately send one — the message
    path already filtered them but this path did not, so a single empty block
    in the ``system`` array was a hard 400 (AUDIT #156).
    """
    text_parts: list[ir.TextPart] = []
    for m in messages:
        if m.role != "system":
            break  # everything after the first non-system turn stays in messages
        text_parts.extend(p for p in m.parts
                          if isinstance(p, ir.TextPart) and p.text)
    if not text_parts:
        return None
    if any(p.cache_control for p in text_parts):
        blocks: list[dict[str, Any]] = []
        for p in text_parts:
            b: dict[str, Any] = {"type": "text", "text": p.text}
            if p.cache_control:
                b["cache_control"] = p.cache_control
            blocks.append(b)
        return blocks
    return "\n".join(p.text for p in text_parts)


_JSON_ONLY_INSTRUCTION = (
    "Respond with a single valid JSON object and nothing else — no prose, "
    "no markdown code fences, no commentary before or after the JSON."
)


def _json_schema_instruction(schema: dict[str, Any] | None) -> str:
    """Instruction telling the model to match a caller-supplied JSON schema.

    The Messages API has no ``response_format`` parameter, so a request that
    arrives in the OpenAI dialect (``json_object`` / ``json_schema``) would
    otherwise be silently dropped and the caller would get prose back.
    """
    if not schema:
        return _JSON_ONLY_INSTRUCTION
    try:
        rendered = orjson.dumps(schema).decode()
    except (TypeError, ValueError):
        return _JSON_ONLY_INSTRUCTION
    return (_JSON_ONLY_INSTRUCTION
            + " The JSON object must conform to this JSON Schema:\n" + rendered)


def _with_response_format_instruction(
    system: str | list[dict[str, Any]] | None,
    response_format: ir.ResponseFormat | None,
) -> str | list[dict[str, Any]] | None:
    """Append the JSON-output instruction to the system prompt.

    Anthropic has no native ``response_format``, so the constraint is carried
    as a system instruction. When the caller already sent a system prompt the
    instruction is appended rather than replacing it; when the prompt was in
    block form (``cache_control`` present) it is appended as a plain trailing
    block so the cached prefix stays byte-identical.
    """
    if response_format is None or response_format.type == "text":
        return system
    instruction = _json_schema_instruction(response_format.json_schema)
    if system is None:
        return instruction
    if isinstance(system, str):
        return system + "\n" + instruction
    # Block form: don't mutate the caller's blocks (that would invalidate the
    # cache prefix); append a separate uncached block.
    return [*system, {"type": "text", "text": instruction}]


def _prefix_token_estimate(req: ir.Request) -> int:
    """Rough token count of the *stable* prefix: tools + system only.

    Deliberately excludes user/assistant turns. Those are the part that
    varies per request, so they must not count toward the "is this worth
    caching" decision — a long final user message does not make the tools
    and system prompt any more cacheable.

    Uses the same chars/4 heuristic as the rest of the codebase rather than
    tiktoken: this runs synchronously inside ``encode_request`` on the hot
    path, and it only needs to be right to within a factor of two.
    """
    chars = 0
    for t in req.tools:
        chars += len(t.name or "")
        chars += len(t.description or "")
        with contextlib.suppress(TypeError, ValueError):
            chars += len(orjson.dumps(t.parameters_json_schema or {}))
    for m in req.messages:
        if m.role != "system":
            continue
        for p in m.parts:
            if isinstance(p, ir.TextPart):
                chars += len(p.text)
    return max(1, chars // 4)


def _count_breakpoints(req: ir.Request) -> int:
    """Breakpoints the caller already placed, so we do not exceed 4."""
    n = 0
    for t in req.tools:
        if t.cache_control:
            n += 1
    for m in req.messages:
        for p in m.parts:
            if getattr(p, "cache_control", None):
                n += 1
    return n


def _image_block(img: ir.ImagePart) -> dict[str, Any]:
    """A Messages-API ``image`` content block, keeping any cache marker."""
    if img.file_id:
        src: dict[str, Any] = {"type": "file", "file_id": img.file_id}
    elif img.url:
        src = {"type": "url", "url": img.url}
    else:
        src = {"type": "base64", "media_type": img.mime, "data": img.b64}
    blk: dict[str, Any] = {"type": "image", "source": src}
    # The decode captured the marker on the image; dropping it on replay
    # re-billed the prefix it marked.
    if img.cache_control:
        blk["cache_control"] = img.cache_control
    return blk


def _flatten_extra_blocks(p: ir.ToolResultPart) -> str:
    """The flattened form the Anthropic decoder produces for ``p``.

    Mirrors ``anthropic_messages.decode_request``'s fallback exactly, so the
    adapter can recognize a ``content`` that IS the stringified extra_blocks
    and suppress the duplicate text block when the native blocks ride along
    (the decode sets both when a result carried no text blocks). The
    fallback stays readable for dialects with no block form; only the one
    wire that carries the blocks natively drops the duplicate.
    """
    others = [b for b in (p.extra_blocks or [])
              if isinstance(b, dict)
              and b.get("type") not in ("image", "input_image")]
    return json.dumps(others) if others else ""


class AnthropicAdapter(WarningMixin):
    provider_type = "anthropic"

    def speaks_messages(self, model_id: str) -> bool:
        """The Messages wire IS this provider's dialect — every model answers
        True (see ``ProviderAdapter.speaks_messages``).
        """
        return True

    def __init__(self) -> None:
        self._init_warnings()
        self._tool_indices: set[int] = set()
        # tool_use id -> tool name, so a server tool's RESULT block (which
        # carries only ``tool_use_id``) can be tagged with the canonical
        # builtin its call was tagged with.
        self._tool_names_by_id: dict[str, str] = {}
        # Usage fields seen at message_start; consumed at message_delta. Held on
        # the instance because the two SSE events arrive in separate calls.
        self._pending_prompt = 0
        self._pending_cached = 0
        self._pending_cache_creation = 0

    def reset(self) -> None:
        """Drop per-stream state so the adapter can serve another stream."""
        self._tool_indices.clear()
        self._tool_names_by_id.clear()
        self._pending_prompt = 0
        self._pending_cached = 0
        self._pending_cache_creation = 0
        self._reset_warnings()

    def headers(self, key: ProviderKeyRef) -> dict[str, str]:
        return {"x-api-key": key.secret, "anthropic-version": "2023-06-01"}

    def realtime_url(self, base_url: str) -> str | None:
        """No Realtime-style WebSocket surface on this provider.

        The /v1/realtime route reads this and answers 501 rather than dialling
        a URL that does not exist, so a client learns the provider cannot serve
        a session instead of hanging on a connection that will never open.
        """
        return None

    def build_url(self, base_url: str, model_id: str, stream: bool) -> str:
        base = base_url.rstrip("/")
        return f"{base}/messages"

    def _should_inject(self, req: ir.Request, params: dict[str, Any],
                       body: dict[str, Any] | None = None) -> bool:
        """Whether breakpoint injection should run for this request."""
        if not params.get("prompt_cache"):
            return False
        # Caller knows best: if it placed any breakpoints, don't second-guess.
        # Bailing out entirely (rather than topping up to 4) keeps us from
        # mixing our guesses with deliberate markers.
        if _count_breakpoints(req) or (body and "cache_control" in body):
            return False
        min_tokens = params.get("prompt_cache_min_tokens")
        if not isinstance(min_tokens, int) or min_tokens <= 0:
            min_tokens = DEFAULT_PROMPT_CACHE_MIN_TOKENS
        est = _prefix_token_estimate(req)
        if est < min_tokens:
            log.debug("prompt_cache_skipped_prefix_too_short",
                      estimate=est, min_tokens=min_tokens)
            return False
        return True

    def _inject_cache_breakpoints(self, req: ir.Request, body: dict[str, Any],
                                  params: dict[str, Any]) -> None:
        """Mark the stable prefix for Anthropic prompt caching (opt-in).

        Why the prefix and not the whole prompt: a cache write happens ONLY
        at the breakpoint, and a read walks back looking for entries *prior
        requests wrote*. Marking the trailing user turn — which differs every
        request — means every call writes a fresh entry and none ever reads
        one, so you pay the 1.25x write premium forever. Anthropic's own
        top-level "automatic caching" has the same flaw for a
        static-system + varying-message prompt, because it places the
        breakpoint on the last cacheable block.

        So: mark the last tool definition and the last system block, never the
        final user turn.

        Opt-in (``prompt_cache``) because this trades a 1.25x write on the
        first call for 0.1x reads afterwards — only worth it when the prefix
        is genuinely reused.
        """
        if not self._should_inject(req, params, body):
            return
        system = body.get("system")
        if system and isinstance(system, list):
            # _with_response_format_instruction appends its instruction as a
            # separate trailing block, so the last block here is either the
            # caller's own system text (stable) or that instruction (which
            # varies with response_format). Mark the last block that is not
            # the instruction.
            idx = len(system) - 1
            if idx > 0 and _JSON_ONLY_INSTRUCTION in system[idx].get("text", ""):
                # Last block is the appended JSON-output instruction, which
                # varies with response_format — step back to the caller's own
                # (stable) system text.
                idx -= 1
            if idx >= 0 and not system[idx].get("cache_control"):
                system[idx]["cache_control"] = {"type": "ephemeral"}

        tools = body.get("tools")
        if tools and isinstance(tools, list):
            last = tools[-1]
            if not last.get("cache_control"):
                last["cache_control"] = {"type": "ephemeral"}

    def encode_request(self, req: ir.Request, model_id: str,
                       deployment_params: dict[str, Any]) -> dict[str, Any]:
        g = req.gen_params
        system = _system_blocks_or_text(req.messages)
        # When injecting cache breakpoints, force the block form up front so
        # the JSON-output instruction (appended below) lands in its OWN
        # trailing block. If it were concatenated into a single string and
        # that string marked, the schema-derived instruction would become part
        # of the cached prefix — and it varies with response_format, so the
        # prefix would stop being stable.
        if isinstance(system, str) and self._should_inject(req, deployment_params):
            system = [{"type": "text", "text": system}]
        # Pairing gate. A hosted call is legal on the wire only with a result
        # naming the same id, or Anthropic rejects the replayed history:
        #   - server tools (web_search, tool_search, ...): the call and its
        #     result travel inside ONE assistant message, so a result outside
        #     that message pairs with nothing;
        #   - MCP (mcp_tool_use): the exchange is two-message by design — the
        #     assistant carries the call and the user message carries
        #     mcp_tool_result; an adjacent pair is legal.
        # An Anthropic-shaped client replays its own history verbatim: paired
        # history round-trips byte-for-byte, an unpaired call is dropped with
        # a caller-visible warning, and an unpaired result's payload rides as
        # text. The Responses dialect — which produces hosted calls on
        # previous_response_id continuation — has no result item at all, so a
        # Responses continuation replayed to Anthropic ships no hosted block.
        def _hosted_calls(m: ir.Message) -> set[str]:
            return {p.id for p in m.parts
                    if isinstance(p, ir.ToolUsePart) and p.builtin is not None}
        _paired_hosted: set[str] = set()
        for m in req.messages:
            _hosted = _hosted_calls(m)
            _paired_hosted.update(
                p.tool_use_id for p in m.parts
                if (isinstance(p, ir.ToolResultPart)
                    and p.block_type != "tool_result"
                    and p.tool_use_id in _hosted))
        for i, m in enumerate(req.messages[:-1]):
            _mcp_calls = {p.id for p in m.parts
                          if isinstance(p, ir.ToolUsePart) and p.builtin is not None
                          and p.block_type == "mcp_tool_use"}
            if not _mcp_calls:
                continue
            _paired_hosted.update(
                p.tool_use_id for p in req.messages[i + 1].parts
                if (isinstance(p, ir.ToolResultPart)
                    and p.block_type == "mcp_tool_result"
                    and p.tool_use_id in _mcp_calls))
        msgs: list[dict[str, Any]] = []
        # ``_system_blocks_or_text`` hoists EVERY system message into the
        # top-level ``system`` field, which is wrong for a mid-conversation
        # system entry: the Messages API accepts ``role: "system"`` inside
        # ``messages`` (mid-conversation-system beta) and moving it to the top
        # changes its position in the cache prefix. Only leading system
        # messages are hoisted; a system entry that follows a non-system
        # message stays in the message list.
        seen_non_system = False
        for m in req.messages:
            if m.role == "system" and not seen_non_system:
                continue
            seen_non_system = True
            blocks: list[dict[str, Any]] = []
            for p in m.parts:
                if isinstance(p, ir.TextPart):
                    if not p.text:
                        # Anthropic 400s on empty text blocks ("text content
                        # blocks must be non-empty"); OpenAI-dialect assistant
                        # turns echo content:"" alongside tool_calls.
                        continue
                    b: dict[str, Any] = {"type": "text", "text": p.text}
                    if p.cache_control:
                        b["cache_control"] = p.cache_control
                    blocks.append(b)
                elif isinstance(p, ir.ImagePart):
                    blocks.append(_image_block(p))
                elif isinstance(p, ir.DocumentPart):
                    doc: dict[str, Any]
                    if p.file_id:
                        doc = {"type": "document",
                               "source": {"type": "file", "file_id": p.file_id}}
                    elif p.url:
                        doc = {"type": "document",
                               "source": {"type": "url", "url": p.url}}
                    else:
                        doc = {"type": "document",
                               "source": {"type": "base64", "media_type": p.mime,
                                          "data": p.b64}}
                    if p.name:
                        doc["title"] = p.name
                    if p.context:
                        doc["context"] = p.context
                    if p.cache_control:
                        doc["cache_control"] = p.cache_control
                    blocks.append(doc)
                elif isinstance(p, ir.AudioPart):
                    # The Messages API has no audio content block. Before
                    # this branch the part fell straight through the loop
                    # with no arm at all — not even a log line — so an
                    # audio attachment vanished with no trace of it
                    # anywhere (AUDIT #499). The drop is unavoidable on
                    # this provider; the SILENCE was not.
                    log.warning("dropping_unsupported_audio_part",
                                provider=self.provider_type, mime=p.mime)
                    self.warn(
                        "an audio attachment was dropped: the Messages API "
                        "has no audio content block")
                elif isinstance(p, ir.ToolUsePart):
                    # Replay the block type the client actually sent. A
                    # provider-hosted call (server_tool_use) or an MCP call
                    # whose result names the same id comes back as the same
                    # type — the pair is the shape the API itself produces.
                    # ``block_type`` carries the original spelling; the name
                    # check is only a fallback for IR built without it
                    # (AUDIT #156). An unpaired hosted call is dropped:
                    # Anthropic rejects it in replayed history, and the
                    # Responses dialect — which produces these on
                    # previous_response_id continuation — has no result item
                    # to pair with.
                    if p.builtin is not None and p.id not in _paired_hosted:
                        log.warning("dropping_unpaired_server_tool_use",
                                    provider=self.provider_type,
                                    builtin=p.builtin)
                        self.warn(
                            "an unpaired provider-hosted call was dropped: "
                            "Anthropic rejects an unpaired server_tool_use "
                            "in replayed history")
                        continue
                    utype = p.block_type or ("server_tool_use"
                                             if bt.is_builtin_name(p.name)
                                             else "tool_use")
                    ub: dict[str, Any] = {"type": utype, "id": p.id,
                                          "name": p.name, "input": p.args}
                    # Re-emit the block's cache breakpoint. It is a position
                    # marker on the PREFIX: dropping it on replay makes every
                    # token before this block a fresh read on the next turn.
                    if p.cache_control:
                        ub["cache_control"] = p.cache_control
                    blocks.append(ub)
                elif isinstance(p, ir.ToolResultPart):
                    # A provider-executed result is legal on the wire only
                    # when it pairs with a hosted call that is itself going
                    # out: Anthropic rejects a result with no call, and an
                    # unpaired call was already dropped above. The Responses
                    # dialect carries no result item, so its hosted turns
                    # arrive with neither — the content rides as text
                    # instead. Images and tool_reference blocks keep their
                    # own form.
                    if (p.block_type != "tool_result"
                            and p.tool_use_id not in _paired_hosted):
                        if p.content:
                            blocks.append({"type": "text", "text": p.content})
                        blocks.extend(_image_block(img) for img in p.images)
                        if p.extra_blocks:
                            blocks.append({"type": "text", "text":
                                           json.dumps(p.extra_blocks,
                                                      ensure_ascii=False)})
                        if p.content or p.extra_blocks or p.images:
                            log.warning("dropping_orphaned_server_tool_result",
                                        provider=self.provider_type,
                                        block_type=p.block_type)
                            self.warn(
                                "an unpaired provider-hosted tool result was "
                                "kept as text: Anthropic rejects it without a "
                                "call in the history")
                        continue
                    # block_type preserves the inbound result-block type
                    # (web_search_tool_result, ...) so replayed server-tool
                    # history keeps its original shape.
                    tr: dict[str, Any] = {"type": p.block_type,
                                          "tool_use_id": p.tool_use_id,
                                          "content": p.content}
                    if p.is_error:
                        tr["is_error"] = True
                    if p.cache_control:
                        tr["cache_control"] = p.cache_control
                    if p.images or p.extra_blocks:
                        # Block-form content: text plus the blocks the inbound
                        # dialect actually carried. Re-emitting a bare string
                        # dropped ``tool_reference`` blocks, and those are the
                        # only channel through which tool search tells the
                        # model which deferred tool to load — the discovery was
                        # silently lost and the tool never became callable.
                        content_blocks: list[dict[str, Any]] = []
                        if p.content and p.content != _flatten_extra_blocks(p):
                            content_blocks.append({"type": "text",
                                                   "text": p.content})
                        content_blocks.extend(_image_block(img)
                                              for img in p.images)
                        content_blocks.extend(p.extra_blocks)
                        tr["content"] = content_blocks
                    blocks.append(tr)
                elif isinstance(p, ir.ThinkingPart):
                    if p.block_type == "redacted_thinking" and p.data is not None:
                        # Encrypted thinking: replay verbatim. Anthropic
                        # requires the block back on the next turn; dropping
                        # it breaks tool-use continuity.
                        blocks.append({"type": "redacted_thinking", "data": p.data})
                        continue
                    if not p.signature:
                        # An UNSIGNED thinking block is rejected by Anthropic
                        # on replay — ``RESEARCH.md:67``: "Anthropic signatures
                        # MUST round-trip unmodified or 400". The upstream
                        # error names nothing the caller sent, so the request
                        # fails on the vendor's terms with no diagnosable
                        # cause.
                        #
                        # Reachable in two ways: a Responses
                        # ``reasoning.encrypted_content`` blob (which no
                        # Anthropic-shaped source signs) replayed here, and an
                        # OpenAI-shaped client's ``reasoning_content`` echoed
                        # back as history. ``AUDIT.md`` #355's fix sketch
                        # asked for exactly this guard ("skip (or refuse) a
                        # ThinkingPart with no signature rather than send it
                        # unsigned"); only the ``encrypted_content`` half
                        # landed (AUDIT #500).
                        #
                        # The block is dropped, not sent: an unsigned replay
                        # is a guaranteed 400, and a dropped thinking block is
                        # a history the API still accepts (the model just
                        # loses the visible reasoning it had produced). The
                        # caller is told, so the loss is not silent.
                        log.warning("dropping_unsigned_thinking_block",
                                    provider=self.provider_type,
                                    text_len=len(p.text))
                        self.warn(
                            "an unsigned thinking block was dropped: this "
                            "provider requires a signed thinking block on "
                            "replay, and the source did not carry one")
                        continue
                    tb: dict[str, Any] = {"type": "thinking", "thinking": p.text}
                    tb["signature"] = p.signature
                    blocks.append(tb)
            if m.role == "assistant":
                role = "assistant"
            elif m.role == "system":
                # Mid-conversation system entry: the API accepts this role in
                # ``messages`` and its position matters to the cache prefix, so
                # pass it through rather than folding it into the user turn.
                role = "system"
            else:
                # user, and tool (tool results ride in a user turn)
                role = "user"
            if not blocks and role == "assistant":
                # A zero-part assistant turn — an empty string, or a refusal
                # the Chat codec decoded to nothing. Dropping it (the old
                # `if blocks:` skip) did not just lose the turn: the *next*
                # message is a user turn, so the adjacent-same-role merge
                # below fused it into this one's predecessor and Anthropic
                # received ONE user message with both questions concatenated
                # (AUDIT #322). The turn has to survive; Anthropic rejects a
                # genuinely empty content block, so carry a single space —
                # the conventional placeholder that preserves role order.
                blocks = [{"type": "text", "text": " "}]
            if blocks:
                if msgs and msgs[-1]["role"] == role:
                    msgs[-1]["content"].extend(blocks)
                else:
                    msgs.append({"role": role, "content": blocks})

        # ``max_tokens: 0`` is Anthropic's documented cache pre-warm signal: the
        # API reads the prompt, writes the cache and returns with zero output
        # tokens. A falsy-or chain turned that into DEFAULT_MAX_TOKENS, so the
        # pre-warm generated and BILLED up to 4096 output tokens and returned a
        # real completion instead of an empty one (AUDIT #156). Test for None
        # explicitly; only a genuinely absent value falls through.
        if g.max_tokens is not None:
            max_tokens = g.max_tokens
        else:
            max_tokens = deployment_params.get("max_tokens") or DEFAULT_MAX_TOKENS
        body: dict[str, Any] = {
            "model": model_id,
            "max_tokens": max_tokens,
            "messages": msgs,
        }
        # Structured outputs: json_schema rides natively as output_config.format
        # (2026 GA shape, no beta header); json_object has no native equivalent
        # and stays a system-prompt instruction.
        if g.response_format is not None and g.response_format.type == "json_schema":
            fmt: dict[str, Any] = {
                "type": "json_schema",
                "schema": g.response_format.json_schema or {"type": "object"},
            }
            if g.response_format.name is not None:
                fmt["name"] = g.response_format.name
            if g.response_format.strict is not None:
                fmt["strict"] = g.response_format.strict
            body["output_config"] = {"format": fmt}
        else:
            system = _with_response_format_instruction(system, g.response_format)
        # output_config.effort is Anthropic's own effort knob (Claude Code's
        # /effort, --effort, CLAUDE_CODE_EFFORT_LEVEL). It rides verbatim rather
        # than through the effort→budget map, because the API has a native
        # field for it. Merge into the same object as ``format`` so a request
        # setting both sends one output_config.
        if g.effort:
            body.setdefault("output_config", {})["effort"] = g.effort
        if system:
            body["system"] = system
        if g.temperature is not None:
            body["temperature"] = g.temperature
        if g.top_p is not None:
            body["top_p"] = g.top_p
        if g.top_k is not None:
            body["top_k"] = g.top_k
        if g.stop:
            body["stop_sequences"] = g.stop

        # Thinking configuration.  Explicit modes (2026): adaptive is
        # model-driven with no budget_tokens; disabled omits thinking entirely.
        # Otherwise 'none' effort explicitly disables thinking; a
        # thinking_budget or any other effort level enables it.  The Anthropic
        # API requires budget_tokens >= 1024 and max_tokens > budget_tokens, so
        # we clamp the budget and raise max_tokens to satisfy that invariant.
        if g.thinking_type == "adaptive":
            body["thinking"] = {"type": "adaptive"}
        elif g.thinking_type == "disabled":
            pass  # no thinking key
        else:
            thinking_enabled = (g.thinking_budget is not None
                                or (g.reasoning_effort is not None
                                    and g.reasoning_effort != "none")
                                # An explicit "enabled" mode turns thinking on
                                # even with no budget: effective_thinking_budget
                                # supplies the default level's budget. Before
                                # this consult the request silently ran with
                                # thinking off on the one provider that named
                                # the mode.
                                or g.thinking_type == "enabled")
            # A zero budget means "thinking disabled" (the inverse of
            # effort_to_thinking_budget("none") is None, and
            # thinking_budget_to_effort(0) == "none"). Before the zero guard
            # this fell through to the clamp below, turning an explicit
            # disable into thinking ON at the 1024 minimum — the opposite of
            # what the caller asked for (Gemini already honors budget 0 as
            # thinkingBudget: 0).
            if g.thinking_budget == 0:
                thinking_enabled = False
            if thinking_enabled:
                budget = g.effective_thinking_budget()
                if budget is None:
                    # No resolvable budget (unknown effort string, or effort
                    # "none" racing a thinking_budget) — thinking cannot be
                    # configured, so leave it OFF. Defaulting to "medium"
                    # silently billed thinking tokens a caller never asked
                    # for (and switched thinking on for a typo effort).
                    thinking_enabled = False
                else:
                    # Clamp to the API minimum
                    budget = max(budget, MIN_THINKING_BUDGET)
                    # max_tokens must be strictly greater than budget_tokens.
                    # A zero cap is the cache pre-warm signal (AUDIT #156) —
                    # raising it to budget+1024 silently billed a pre-warm
                    # as a full thinking completion (round 194), so the
                    # clamp only lifts a *positive* cap that the invariant
                    # would otherwise reject. A contradictory (0 cap +
                    # thinking) request forwards as written, exactly as it
                    # does with thinking off.
                    if 0 < body["max_tokens"] <= budget:
                        body["max_tokens"] = budget + 1024
                    body["thinking"] = {"type": "enabled", "budget_tokens": budget}

        # Extras: keys the Anthropic codec recognized as this provider's own
        # 2026 surface ride through; anything else only under drop_params=False
        # (mirrors the OpenAI adapter's policy).
        for k, v in req.extras.items():
            if k in _ANTHROPIC_STANDARD or not deployment_params.get("drop_params", True):
                body.setdefault(k, v)

        # Sampling params the Messages API has no field for. Reported to the
        # caller, who set the constraint (AUDIT #498) — a ``seed`` is often
        # set precisely to make a run reproducible, and a caller that
        # believes it is reproducing a run that is not reproducible is worse
        # off than one that was told the knob was dropped.
        if g.seed is not None:
            self.warn("seed has no Messages API equivalent and was dropped")
        # parallel is this API's default, so a True constraint is satisfied
        # without a field — but the caller set it explicitly and deserves the
        # same "your knob did not apply" report the seed gets (only the False
        # direction maps, through disable_parallel_tool_use).
        if g.parallel_tool_calls is True:
            self.warn(
                "parallel_tool_calls=true has no Messages API equivalent "
                "(parallel is the default) and was dropped")
        # OpenAI-2026 platform params the caller set (logit_bias,
        # frequency_penalty, service_tier, …). The Messages API has no such
        # fields, so the upstream honoured and billed for nothing. The
        # caller is told which ones did not apply (AUDIT #501).
        for name in unhonoured_platform_params(req.extras):
            self.warn(
                f"'{name}' has no Messages API equivalent and was dropped")

        if req.tools:
            rendered: list[dict[str, Any]] = []
            for t in req.tools:
                if t.builtin is None:
                    # Function tool with the optional properties Anthropic
                    # supports: strict (OpenAI structured-output strictness),
                    # input_examples (Anthropic-specific), cache_control
                    # (prompt-cache breakpoint on the tool def), defer_loading
                    # (tool search: keep the definition out of context until a
                    # search discovers it).
                    entry = {"name": t.name, "description": t.description,
                             "input_schema": t.parameters_json_schema}
                    if t.strict is not None:
                        entry["strict"] = t.strict
                    if t.input_examples is not None:
                        entry["input_examples"] = t.input_examples
                    if t.defer_loading is not None:
                        entry["defer_loading"] = t.defer_loading
                    if t.cache_control is not None:
                        entry["cache_control"] = t.cache_control
                    rendered.append(entry)
                    continue
                wt = bt.wire_type_for("anthropic", t.builtin)
                if wt is None:
                    # A builtin the canonical registry does not know. Re-emit
                    # its original spelling only when THIS surface declared it
                    # (an Anthropic client's own code_execution / bash / …), so
                    # an Anthropic -> Anthropic round trip keeps the tool
                    # instead of silently serving a tool-less request (round
                    # 178). A spelling from another surface stays dropped.
                    wt = bt.passthrough_wire_type("anthropic", t)
                if wt is None:
                    # Unhostable on Anthropic (a builtin decoded on another
                    # surface): drop, don't mangle — and tell the caller, who
                    # set the tool and is the one paying for the request.
                    log.warning("dropping_unhostable_builtin_tool",
                                builtin=t.builtin, provider="anthropic")
                    self.warn(
                        f"builtin tool '{t.name or t.builtin}' has no "
                        "Messages API equivalent and was dropped")
                    continue
                # Native server-tool shape: type + canonical name + the config
                # keys Anthropic understands. search_context_size has no
                # Anthropic equivalent (count vs context budget) — dropped.
                # The API rejects ``defer_loading`` on the search tool itself
                # (it must stay loadable or nothing can be discovered), so it
                # is never rendered here.
                entry = {"type": wt, "name": t.name or t.builtin}
                cfg = t.builtin_config or {}
                for k in ("max_uses", "allowed_domains", "blocked_domains",
                          "user_location"):
                    if k in cfg:
                        entry[k] = cfg[k]
                if t.cache_control is not None:
                    entry["cache_control"] = t.cache_control
                rendered.append(entry)
            if rendered:
                body["tools"] = rendered
            tc = req.tool_choice
            disable = g.disable_parallel_tool_use
            if isinstance(tc, ir.ToolChoiceNone):
                tc_obj: dict[str, Any] = {"type": "none"}
            elif isinstance(tc, ir.ToolChoiceAuto):
                tc_obj = {"type": "auto"}
            elif isinstance(tc, ir.ToolChoiceRequired):
                tc_obj = {"type": "any"}
            elif isinstance(tc, ir.ToolChoiceNamed):
                tc_obj = {"type": "tool", "name": tc.name}
            else:
                tc_obj = None
            if tc_obj is not None:
                if disable is not None:
                    tc_obj["disable_parallel_tool_use"] = disable
                body["tool_choice"] = tc_obj
            elif disable is not None:
                # No explicit tool_choice, but disable_parallel_tool_use was set.
                # Anthropic requires it inside a tool_choice object; use the
                # default "auto" as the carrier.
                body["tool_choice"] = {"type": "auto",
                                       "disable_parallel_tool_use": disable}
        if req.stream:
            body["stream"] = True
        # Last: needs body["tools"] and body["system"] fully rendered.
        self._inject_cache_breakpoints(req, body, deployment_params)
        return body

    def decode_response(self, status: int, body: bytes) -> ir.AssistantTurn:
        data = orjson.loads(body)
        turn = ir.AssistantTurn()
        for block in as_list(data.get("content")):
            if not isinstance(block, dict):
                # An explicit null / typed-wrong entry must be skipped, not
                # crash on ``block.get`` (AUDIT #247).
                continue
            btype = block.get("type")
            if btype == "text":
                raw = block.get("text", "")
                turn.text += raw if isinstance(raw, str) else ""
            elif btype == "thinking":
                rt = block.get("thinking", "")
                sig = block.get("signature")
                turn.thinking.append(ir.ThinkingPart(
                    rt if isinstance(rt, str) else "",
                    sig if isinstance(sig, str) else None))
            elif btype == "redacted_thinking":
                rd = block.get("data", "")
                turn.thinking.append(ir.ThinkingPart(
                    text="", block_type="redacted_thinking",
                    data=rd if isinstance(rd, str) else ""))
            elif btype == "tool_use":
                # A JSON null id/name must not reach the client; the id would
                # otherwise be coerced by ToolUsePart.__post_init__ to the
                # literal "None" (AUDIT #232).
                turn.tool_calls.append(ir.ToolUsePart(
                    id=as_str(block.get("id")), name=as_str(block.get("name")),
                    args=block.get("input") or {}))
            elif btype in ("server_tool_use", "mcp_tool_use"):
                # Provider-executed tools (web_search, code_execution, an MCP
                # tool, ...). These look like tool_use to the caller, but their
                # results arrive as *_tool_result blocks in the same response
                # and the CLIENT never dispatched them. Tag with ``builtin`` so
                # the Anthropic encoder suppresses an unpaired one instead of
                # emitting a phantom tool call Claude Code cannot execute (it
                # would try, find no such tool, and 400 on the next turn).
                # ``block_type`` preserves the original spelling: an
                # ``mcp_tool_use`` must come back as ``mcp_tool_use`` or its
                # paired ``mcp_tool_result`` is unpaired on replay (AUDIT #156).
                # The streaming path has tagged these since the builtin work;
                # the sync path did not, so identical upstream output produced
                # a clean stream and a phantom call depending on `stream`.
                turn.tool_calls.append(ir.ToolUsePart(
                    id=as_str(block.get("id")), name=as_str(block.get("name")),
                    args=block.get("input") or {},
                    builtin=(as_str(block.get("name")) or "server_tool"),
                    block_type=btype))
            elif isinstance(btype, str) and btype.endswith("_tool_result"):
                # A provider-executed tool's RESULT block. Carried whole so the
                # Anthropic encoder can re-emit it; without it the client lost
                # the search hits and the ``tool_reference`` entries that tell
                # the model which deferred tool it may now call, and the paired
                # ``server_tool_use`` replayed unpaired (AUDIT #158).
                turn.server_blocks.append(dict(block))
        sr = data.get("stop_reason", "end_turn")
        turn.stop_reason = _STOP_REASON_IN.get(
            sr if isinstance(sr, str) else "", "stop")
        turn.stop_sequence = data.get("stop_sequence")
        u = as_dict(data.get("usage"))
        # output_tokens_details.thinking_tokens is where Anthropic reports
        # reasoning tokens (newer API); fall back to 0 when absent.
        out_details = as_dict(u.get("output_tokens_details"))
        turn.usage = ir.Usage(
            prompt_tokens=_token_count(u.get("input_tokens")),
            completion_tokens=_token_count(u.get("output_tokens")),
            cached_tokens=_token_count(u.get("cache_read_input_tokens")),
            cache_creation_tokens=_token_count(u.get("cache_creation_input_tokens")),
            reasoning_tokens=_token_count(out_details.get("thinking_tokens")),
            # Messages usage reports ``input_tokens`` EXCLUDING cache reads —
            # the fact pricing has to subtract (or not) cached tokens. Record
            # it here, where the body is visible, instead of leaving the
            # gateway to infer it from the deployment's wire shape.
            cached_in_prompt=False,
        )
        return turn

    @staticmethod
    def _block_index(payload: dict[str, Any]) -> int | None:
        """The frame's content-block index, or ``None`` when it names no block.

        ``payload.get("index", 0)`` defaults only a MISSING key: an upstream
        frame (or a re-serializing proxy) carrying ``"index": [0]`` put a list
        into ``self._tool_indices.add(idx)`` and raised ``TypeError: unhashable
        type`` straight out of the decoder. That escape is not cosmetic — the
        pump turns it into a ``StreamError``, bills the partial, records a fail
        and moves a HEALTHY key to ``cooling`` for a frame carrying no
        semantics.

        Two classes of wrong value, handled differently because they mean
        different things:

        * **A float that is numerically whole** (``1.0``) is the SAME block as
          ``1`` — the int-ness was lost in transit, not the identity. It is
          normalized, not discarded. Falling back to ``0`` here would route one
          tool call's argument fragments onto a *different* tool call, whose
          args then concatenate into unparseable JSON (AUDIT #419).
        * **Anything else** (a list/dict/str, a bool, a non-integral float)
          names no block that can be recovered, so it returns ``None`` and the
          caller drops the frame. Round 128 used to guess ``0`` here "so the
          frame is kept", but ``0`` is a real block: when a call is open there,
          the fragment is appended to that *different* tool call's JSON — the
          exact corruption #419 documents, and one that a client cannot detect
          because the stream still terminates cleanly. An unreadable index
          loses one fragment; guessing loses a healthy call's arguments.

        ``bool`` is rejected even though ``isinstance(True, int)`` is True, per
        the sibling decoders (AUDIT #384): ``True`` would collide with ``1`` as
        a set member. A numeric *string* is rejected for the same reason from
        the other side — ``"1"`` and ``1`` are distinct dict keys, so coercing
        it would split one call across two blocks.

        Note ``hash(1.0) == hash(1)``, so testing membership against the open
        set would have silently passed for the float case. The distinction has
        to be made on the type.
        """
        idx = payload.get("index", 0)
        if isinstance(idx, bool):
            return None
        if isinstance(idx, float) and idx.is_integer():
            return int(idx)
        if not isinstance(idx, int):
            return None
        return idx

    def _flush_open_tools(self) -> list[dl.IRStreamDelta]:
        """Close every still-open tool call.

        Used by the ``[DONE]`` arm: a stream that ends on the sentinel
        instead of a ``message_stop`` would otherwise leave its tool calls
        open, so the client received a ``tool_use`` block that never
        stopped — a shape Anthropic rejects when the history is replayed
        (the same defect the OpenAI-wire decoders fixed under AUDIT #133).
        Returns ``[]`` when nothing is open, so the plain-text ``[DONE]``
        path stays byte-identical to the native-terminator path.
        """
        out = [dl.ToolCallClose(index=open_idx)
               for open_idx in sorted(self._tool_indices)]
        self._tool_indices.clear()
        return out

    def decode_stream_event(self, event: str, data: str) -> list[dl.IRStreamDelta]:
        if data == "[DONE]":
            # The OpenAI terminator, on an Anthropic-typed upstream.
            #
            # A provider entry typed ``anthropic`` whose upstream actually
            # speaks OpenAI shape is the common self-hosted-relay case
            # (newapi/one-api/LiteLLM-style proxies normalise every upstream
            # to OpenAI and append ``[DONE]`` universally). The decoder had
            # no terminator arm, so the sentinel fell through
            # ``orjson.JSONDecodeError -> return []``: the body ended with no
            # ``Finish`` and no ``StreamEnd``, the pump read that as a
            # truncation and queued
            # ``StreamError("upstream stream ended without completion")``
            # AFTER the content was already delivered — and recorded a fail
            # against a perfectly healthy deployment, so past
            # ``allowed_fails`` a misconfigured relay retired a working
            # credential (AUDIT #420).
            #
            # Every OpenAI-wire sibling already had this arm
            # (``openai_adapter.py:537``, ``nim_adapter.py:303``,
            # ``openrouter_adapter.py``, ``opencode_adapter.py``); the
            # Anthropic one was the only decoder without it.
            out = self._flush_open_tools()
            if out:
                # Tool calls were delivered, so the stop reason is
                # content-derived, not "stop" — the same reasoning the
                # OpenAI-wire arms use.
                out.append(dl.Finish("tool_call"))
            out.append(dl.StreamEnd())
            return out
        try:
            payload = orjson.loads(data)
        except json.JSONDecodeError:
            return []
        if not isinstance(payload, dict):
            # A non-dict frame (null/number/string/array) must be ignored, not
            # crash on ``payload.get``. The AttributeError escaped into the
            # pump's generic handler, which cooled a healthy deployment and
            # fed the key's retirement ladder for a frame carrying no semantic
            # content (AUDIT #153 — the same frame class #110/#136 fixed for
            # the openai/gemini adapters).
            return []
        etype = payload.get("type", event)
        out: list[dl.IRStreamDelta] = []
        # Typed-wrong nested fields are coerced to their empty shape rather
        # than crashing (AUDIT #153): ``payload.get("message", {})`` only
        # defaults a *missing* key, not a null/typed-wrong value.
        m = payload.get("message")
        if etype == "message_start":
            m = m if isinstance(m, dict) else {}
            u = m.get("usage")
            u = u if isinstance(u, dict) else {}
            self._pending_prompt = _token_count(u.get("input_tokens"))
            self._pending_cached = _token_count(u.get("cache_read_input_tokens"))
            self._pending_cache_creation = _token_count(
                u.get("cache_creation_input_tokens"))
            # Anthropic reports prompt/cache usage HERE, before any content,
            # and Claude Code drives its context meter and auto-compact
            # decision off this value. Carry it on StreamStart so the encoder
            # can emit it in message_start instead of zeros (AUDIT #156).
            out.append(dl.StreamStart(
                model=m.get("model", ""),
                prompt=self._pending_prompt,
                cached=self._pending_cached,
                cache_creation=self._pending_cache_creation))
        elif etype == "content_block_start":
            cb = payload.get("content_block")
            cb = cb if isinstance(cb, dict) else {}
            idx = self._block_index(payload)
            if cb.get("type") == "redacted_thinking":
                # Anthropic's extended-thinking redaction: an opaque encrypted
                # blob that MUST be replayed verbatim on the next turn or the
                # provider rejects the history. The non-streaming decoder
                # already preserves it; the streaming path dropped it because
                # only tool blocks were recognized (AUDIT #103). Carry it as a
                # redacted ThinkingDelta so the encoder re-emits the block.
                out.append(dl.ThinkingDelta(
                    text="", block_type="redacted_thinking",
                    data=cb.get("data", "")))
            elif cb.get("type") in ("tool_use", "server_tool_use", "mcp_tool_use"):
                if idx is None:
                    # The frame names no recoverable block, so there is no
                    # index to open the call on. Guessing 0 would supersede
                    # (and close) whatever call is open there, and route this
                    # call's arguments onto it (AUDIT #419).
                    return out
                if idx in self._tool_indices:
                    # A second ``content_block_start`` on an index that is
                    # still OPEN supersedes the first call. Emitting a second
                    # ``ToolCallOpen`` broke the strictly nested
                    # ``Open -> ArgsDelta* -> Close`` contract: the encoder
                    # remapped the new block to a fresh index, so the client
                    # was left with a ``tool_use`` block (the superseded call's)
                    # that never received its ``content_block_stop`` (AUDIT
                    # #243). Close the superseded call first — the same
                    # disposition the OpenAI-wire decoders apply to a new id on
                    # a live index (#473/#156).
                    out.append(dl.ToolCallClose(index=idx))
                    self._tool_indices.discard(idx)
                self._tool_indices.add(idx)
                # server_tool_use = provider-hosted builtin call (web_search,
                # code_execution, ...): tag the delta so downstream encoders
                # suppress (A1) or re-render as a hosted item instead of a
                # phantom function call. Any server_tool_use block is
                # provider-executed by definition, known to the registry or not.
                is_server = cb.get("type") in ("server_tool_use", "mcp_tool_use")
                # A JSON null id/name must not reach the client (AUDIT #232).
                cid = as_str(cb.get("id"))
                cname = as_str(cb.get("name"))
                out.append(dl.ToolCallOpen(
                    index=idx, id=cid, name=cname,
                    builtin=(cname or "server_tool") if is_server else None,
                    block_type=cb.get("type")))
                if is_server and cid:
                    # Remember the pairing: the result block names only the id.
                    self._tool_names_by_id[cid] = cname or "server_tool"
            elif isinstance(cb.get("type"), str) and cb["type"].endswith("_tool_result"):
                # A provider-executed tool's RESULT block, streamed whole right
                # after its call. It carries the search hits and the
                # ``tool_reference`` blocks that tell the model which deferred
                # tool it may now call, so dropping it (the previous behaviour —
                # only tool_use/server_tool_use were recognized) left Claude
                # Code with a search trace and no results.
                #
                # ``cb.get("tool_use_id", "")`` defaults only a MISSING key, so
                # an unhashable value (a list/dict from a malformed frame or a
                # re-serializing proxy) was hashed straight into the dict lookup
                # and raised ``TypeError: unhashable type`` out of the decoder
                # — the same crash-and-cool consequence as the unguarded
                # ``index``. Every sibling arm in this branch already coerces
                # (``as_str`` on the id above, ``isinstance(..., str)`` on the
                # block type), so use the same helper here.
                tid = cb.get("tool_use_id")
                if idx is None:
                    # Same rule as the call arms: an unreadable index names no
                    # block, and the result's own numbering cannot be guessed
                    # without misnumbering the client's content blocks.
                    return out
                out.append(dl.ServerToolResultDelta(
                    index=idx, block=cb,
                    builtin=self._tool_names_by_id.get(
                        tid if isinstance(tid, str) else "")))
        elif etype == "content_block_delta":
            d = payload.get("delta")
            d = d if isinstance(d, dict) else {}
            dtype = d.get("type")
            if dtype == "text_delta":
                raw = d.get("text", "")
                out.append(dl.TextDelta(raw if isinstance(raw, str) else ""))
            elif dtype == "thinking_delta":
                rt = d.get("thinking", "")
                out.append(dl.ThinkingDelta(rt if isinstance(rt, str) else ""))
            elif dtype == "signature_delta":
                out.append(dl.ThinkingDelta("", signature=d.get("signature")))
            elif dtype == "input_json_delta":
                # ``d.get("partial_json", "")`` defaults only a *missing* key:
                # a JSON ``null`` (or any typed-wrong value) passed straight
                # into the delta, whose ``args_fragment`` is contractually
                # ``str``. The gateway folds fragments with ``"".join()``, so
                # a null raised mid-stream after the client already had a 200
                # (AUDIT #160). Gate exactly like the sibling arms above.
                frag = d.get("partial_json")
                idx = self._block_index(payload)
                # The fragment is only meaningful for a call that is OPEN: the
                # IR contract puts ToolCallArgsDelta strictly inside
                # Open -> ArgsDelta* -> Close. An unreadable index (None) or
                # one that never opened used to emit a delta anyway, which is
                # either an orphan every encoder drops or — when block 0 is
                # open — another call's arguments appended to block 0's JSON
                # (AUDIT #419). Drop it; there is no block it can belong to.
                if idx is not None and idx in self._tool_indices:
                    out.append(dl.ToolCallArgsDelta(
                        index=idx,
                        args_fragment=frag if isinstance(frag, str) else ""))
        elif etype == "content_block_stop":
            # only tool_use blocks close a tool call; text/thinking stops are not
            # tool-call lifecycle events
            idx = self._block_index(payload)
            if idx is None:
                # An unreadable stop index names no block. With exactly one
                # call open there is only one thing it can refer to, so close
                # that one — leaving it open emits a tool_use block that never
                # stops, which the client's next replay is rejected for. With
                # several open it is genuinely ambiguous: drop the frame rather
                # than close the wrong call (AUDIT #419).
                if len(self._tool_indices) != 1:
                    return out
                idx = next(iter(self._tool_indices))
            if idx in self._tool_indices:
                self._tool_indices.discard(idx)
                out.append(dl.ToolCallClose(index=idx))
        elif etype == "message_delta":
            d = payload.get("delta")
            d = d if isinstance(d, dict) else {}
            u = payload.get("usage")
            u = u if isinstance(u, dict) else {}
            sr = d.get("stop_reason", "end_turn")
            out_details = u.get("output_tokens_details")
            out_details = out_details if isinstance(out_details, dict) else {}
            out.append(dl.UsageFinal(
                prompt=getattr(self, "_pending_prompt", 0),
                cached=getattr(self, "_pending_cached", 0),
                cache_creation=getattr(self, "_pending_cache_creation", 0),
                reasoning=_token_count(out_details.get("thinking_tokens")),
                output=_token_count(u.get("output_tokens")),
                # Streaming half of the same convention (see decode_response).
                cached_in_prompt=False))
            out.append(dl.Finish(_STOP_REASON_IN.get(
                sr if isinstance(sr, str) else "", "stop"),
                                 stop_sequence=d.get("stop_sequence")))
        elif etype == "message_stop":
            out.append(dl.StreamEnd())
        elif etype == "error":
            err = payload.get("error")
            err = err if isinstance(err, dict) else {}
            etype_val = err.get("type")
            out.append(dl.StreamError(
                message=err.get("message", "unknown anthropic error"),
                kind="status",
                etype=etype_val if isinstance(etype_val, str) else None))
        return out


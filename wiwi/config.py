"""Config loading: wiwi.yaml -> typed models, os.environ/ interpolation, fail-fast validation."""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any, Literal

import structlog
import yaml
from dotenv import load_dotenv
from pydantic import BaseModel, ConfigDict, Field, field_validator, model_validator

log = structlog.get_logger("wiwi.config")


class ConfigError(Exception):
    """Raised with file/line context when the config is invalid."""


def load_env(path: str | Path = ".env") -> None:
    """Load .env file into os.environ if it exists.

    Called early so that DATABASE_URL, WIWI_MASTER_KEY, provider keys, and
    WIWI_CONFIG are available before config parsing.  Existing environment
    variables are never overwritten — .env only fills gaps.
    """
    p = Path(path)
    if p.is_file():
        load_dotenv(p, override=False)


# Every provider type that ships with wiwi. This is the single source of truth
# — the router (catalog), the admin API (add/patch validation), and the Pydantic
# config schema all reference this list so a new provider type can't be added in
# one place without the others noticing. Mirrors registry.get_adapter().
PROVIDER_TYPES: tuple[str, ...] = (
    "openai",
    "anthropic",
    "gemini",
    "openai-compatible",
    "openrouter",
    "gmicloud",
    "bai",
    "nvidia-nim",
    "cline",
    "opencode",
    "hermes",
    "ifm",
)


def _split_env_list(value: str) -> list[str]:
    """Split a list-valued env var on commas and/or whitespace."""
    for sep in (",", " ", "\t", "\n"):
        value = value.replace(sep, "\x00")
    return [entry for entry in value.split("\x00") if entry]


def _interpolate(value: Any) -> Any:
    """Recursively resolve `os.environ/NAME` strings.

    Missing env vars resolve to an empty string rather than crashing, so the
    example config (which references many optional provider keys) can load in
    a fresh container.  Providers with empty keys are filtered out in _validate.

    A *list-typed* target reads ``NAME`` as a comma- or whitespace-separated
    list (see ``_split_env_list``), so the one list in the config that a
    container must set for itself — ``general_settings.trusted_proxies``, which
    turns on the TLS-proxy handling behind a load balancer/ingress/CDN — is
    settable from the environment instead of only from the YAML file.
    """
    if isinstance(value, str) and value.startswith("os.environ/"):
        var = value[len("os.environ/"):]
        return os.getenv(var, "")
    # A list whose first element is a single `os.environ/NAME` string is the
    # list-valued form: `trusted_proxies: [os.environ/WIWI_TRUSTED_PROXIES]`.
    if (isinstance(value, list) and len(value) == 1
            and isinstance(value[0], str)
            and value[0].startswith("os.environ/")):
        return _split_env_list(os.getenv(value[0][len("os.environ/"):], ""))
    if isinstance(value, dict):
        return {k: _interpolate(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_interpolate(v) for v in value]
    return value


class KeyDef(BaseModel):
    label: str = "default"
    key: str
    weight: int = 1
    enabled: bool = True

    @field_validator("key")
    @classmethod
    def _key_required(cls, v: str) -> str:
        if not v.strip():
            msg = "provider key entry needs a non-empty 'key'"
            raise ValueError(msg)
        return v

    @field_validator("weight")
    @classmethod
    def _weight_positive(cls, v: int) -> int:
        """Reject a non-positive weight. Smooth WRR adds every candidate's
        weight to its deficit each round, so a ``0`` or negative entry turns a
        whole pool's traffic into "whoever the max lands on" — at ``weight: -1``
        the healthy peer's deficit goes *negative* and it is starved forever
        while the negative key absorbs 100 % of traffic (AUDIT #306). The admin
        API already clamps to ``>= 1``; the config path was the inconsistent
        one."""
        if v < 1:
            msg = "key weight must be >= 1"
            raise ValueError(msg)
        return v


class ProviderDef(BaseModel):
    name: str
    provider: Literal[PROVIDER_TYPES]  # type: ignore[valid-type]
    base_url: str | None = None
    # None = not set here; ``WiwiConfig._fill_provider_timeouts`` resolves it
    # to ``router_settings.timeout`` before anything reads it.
    timeout_s: float | None = None
    extra_headers: dict[str, str] = Field(default_factory=dict)
    # When True (default), keys are selected via smooth weighted round-robin.
    # When False, keys are used sequentially (first available, in label order).
    round_robin: bool = True
    # False takes the whole account out of rotation without deleting it or
    # touching its keys: every deployment backed by this provider reports
    # unavailable and pick_key refuses it. The admin PATCH persists the flag,
    # so a disabled account stays disabled across a restart.
    enabled: bool = True
    keys: list[KeyDef] = Field(default_factory=list)
    # Optional caller-facing alias for this account.  When set, clients can
    # request a model by the alias id and the router will resolve it to a
    # model_name the same way ``model_group_alias`` does.  Multiple providers
    # that share an alias automatically pool into a single cross-provider
    # weighted round-robin for any model_name they both serve.
    alias_id: str | None = None

    @field_validator("keys")
    @classmethod
    def _need_keys(cls, v: list[KeyDef]) -> list[KeyDef]:
        if not v:
            msg = "provider needs at least one key entry"
            raise ValueError(msg)
        return v

    @field_validator("alias_id")
    @classmethod
    def _alias_id_format(cls, v: str | None) -> str | None:
        if v is None:
            return v
        v = v.strip()
        if not v:
            return None
        if any(c.isspace() for c in v):
            msg = "alias_id must not contain whitespace"
            raise ValueError(msg)
        return v


class DeploymentParams(BaseModel):
    provider: str  # provider account name from providers:
    model: str     # provider-native model id, e.g. "gpt-4o" or "anthropic/claude-..." style id
    weight: int = 1
    max_tokens: int | None = None
    rpm: int | None = None
    tpm: int | None = None
    # Concurrency ceiling for deployments of this model. Overrides
    # ``router_settings.max_inflight`` for this model alone, so one expensive
    # model can be capped harder than its siblings on the same provider.
    max_inflight: int | None = None
    timeout: float | None = None
    extra_headers: dict[str, str] = Field(default_factory=dict)
    # Extra JSON fields merged into the upstream request body at encode time.
    # Used for provider-specific routing knobs, e.g. OpenRouter's ``provider``
    # object: ``extra_body: {provider: {only: ["gmicloud"]}}``.
    extra_body: dict[str, Any] = Field(default_factory=dict)
    # Anthropic prompt caching: opt-in injection of ``cache_control``
    # breakpoints on the STABLE prefix (last tool def + last system block).
    # The trailing user turn is deliberately never marked — it varies per
    # request, and a breakpoint on changing content writes a new cache entry
    # every call and never reads one (you pay the 1.25x write premium forever).
    # Only worth enabling when the prefix is genuinely reused across calls.
    prompt_cache: bool = False
    # Minimum estimated prefix tokens before a breakpoint is added. Anthropic
    # silently skips caching below a model-specific minimum (512-4096), so
    # marking a short prefix is a write that will never be read. None = the
    # adapter default (1024).
    prompt_cache_min_tokens: int | None = None
    # OpenCode Zen free-tier fingerprint: inject the client's inert ``read``/
    # ``shell`` decoy tools into ``*-free`` requests and filter out any call
    # that comes back aimed at one. **On by default** — the upstream gate is
    # real, and a free-model request without them answers ``403 FreeTierError``.
    # Set ``false`` for a deployment that serves only paid models.
    opencode_free_tier_cloak: bool = True

    @field_validator("rpm", "tpm", "max_inflight")
    @classmethod
    def _limits_must_be_positive(cls, v: int | None, info) -> int | None:
        """Reject a non-positive cap instead of silently ignoring it.

        ``rpm: 0`` reads as "no requests allowed" but the enforcement check
        treats a falsy limit as "no cap", so a zero slipped through as an
        unlimited deployment — the exact silent no-op AUDIT #101 is about.
        A negative value has no sensible meaning at all.
        """
        if v is not None and v <= 0:
            msg = f"{info.field_name} must be a positive integer"
            raise ValueError(msg)
        return v

    @field_validator("weight")
    @classmethod
    def _weight_positive(cls, v: int) -> int:
        """Reject a non-positive deployment weight.

        ``weight`` feeds the same smooth-WRR arithmetic as a key weight: a
        ``0`` or negative entry does not merely go unserved, it *starves its
        peers* while absorbing 100 % of the group's traffic (AUDIT #306). The
        admin Combos API clamps to ``>= 1``; this keeps the YAML path from
        accepting what the API rejects.
        """
        if v < 1:
            msg = "weight must be >= 1"
            raise ValueError(msg)
        return v


class ModelEntry(BaseModel):
    model_name: str
    wiwi_params: DeploymentParams


class ModelAliasEntry(BaseModel):
    """Rich-form entry in ``model_group_alias``. Modelled on shinway's
    ``OAuthModelAlias``: ``target`` is the resolved group, ``force_mapping``
    controls whether the response echoes the client alias (``True`` — the
    wiwi/LiteLLM default) or reveals the resolved group (``False``),
    ``display_name`` is an optional human label surfaced by the admin UI
    and the public catalog, and ``fork`` is accepted for config parity but
    is rejected by the admin endpoint until implemented.
    """
    model_config = ConfigDict(extra="forbid")
    target: str
    force_mapping: bool = True
    display_name: str | None = None
    fork: bool = False


# ``model_group_alias`` values exist in three shapes depending on where they
# came from: a plain ``str`` in YAML, a ``ModelAliasEntry`` in the live router,
# and a ``dict`` in JSON and in the DB overlay. Every consumer has to convert
# between them. These three helpers live here, beside the type they normalize,
# rather than in ``server/app.py`` — the backup/restore module needs them too
# and ``app.py`` is not importable from a library module.


def coerce_alias_value(v: object) -> str | ModelAliasEntry | None:
    """Normalize a ``model_group_alias`` value to ``str | ModelAliasEntry``.

    - ``str`` → returned as-is (back-compat for plain YAML aliases).
    - ``ModelAliasEntry`` → returned as-is.
    - ``dict`` (from JSON / DB overlay) → validated via ``ModelAliasEntry``;
      returns ``None`` if the dict is malformed (caller treats as error).
    Anything else returns ``None`` (caller treats as error)."""
    if isinstance(v, ModelAliasEntry):
        return v
    if isinstance(v, str):
        return v
    if isinstance(v, dict):
        try:
            return ModelAliasEntry.model_validate(v)
        except (ValueError, TypeError):
            return None
    return None


def alias_value_to_json(v: object) -> str | dict:
    """Serialize a ``model_group_alias`` value for JSON output.

    Plain strings pass through; ``ModelAliasEntry`` values are dumped via
    ``model_dump`` so ``/admin/models`` and ``/public/models`` always emit a
    consistent shape for clients to parse."""
    if isinstance(v, ModelAliasEntry):
        return v.model_dump()
    return v  # str, or whatever was loaded (string back-compat)


def alias_value_eq(a: object, b: object) -> bool:
    """Compare two alias values regardless of form (str vs ModelAliasEntry
    vs dict). Used to compute the overlay diff at write time without
    spuriously re-persisting values that didn't change form."""
    a_d = a if isinstance(a, dict) else alias_value_to_json(a)
    b_d = b if isinstance(b, dict) else alias_value_to_json(b)
    return a_d == b_d


class RouterSettings(BaseModel):
    routing_strategy: Literal["simple-shuffle", "least-busy", "latency-based"] = "simple-shuffle"
    num_retries: int = 2
    # Gateway-wide per-request timeout, used for any provider that does not set
    # its own ``timeout_s`` (resolved in WiwiConfig._fill_provider_timeouts).
    # A deployment's ``wiwi_params.timeout`` still overrides both.
    timeout: float = 120.0
    allowed_fails: int = 3
    cooldown_time: float = 30.0
    fallbacks: dict[str, list[str]] = Field(default_factory=dict)
    context_window_fallbacks: dict[str, list[str]] = Field(default_factory=dict)
    model_group_alias: dict[str, str | ModelAliasEntry] = Field(default_factory=dict)
    global_rpm: int | None = None
    global_tpm: int | None = None
    # Streaming resilience
    stream_idle_timeout_s: float = 30.0  # max seconds between upstream chunks
    # Separate, much larger budget for the phase *before* the upstream produces
    # its first content-bearing delta. Silence there is normal — a reasoning
    # model (or a cache-miss prompt) can queue and think for minutes before the
    # first token — so charging it against the inter-chunk watchdog cut healthy
    # long generations at ``stream_idle_timeout_s`` (AUDIT #356). Once content
    # has flowed the tight watchdog applies again: a gap that long mid-stream
    # really is a dead connection. <= 0 falls back to
    # ``stream_idle_timeout_s`` (the pre-#356 behaviour).
    stream_first_chunk_timeout_s: float = 300.0
    # SSE keep-alive. Anthropic's wire has a named ``ping`` event for exactly
    # this: a long thinking phase produces no upstream bytes, and an idle
    # proxy/ALB reaps the connection mid-turn. Claude Code's SSE reader skips
    # pings, and the official SDKs do too. 0 disables. Must stay below
    # ``stream_idle_timeout_s`` to be useful — the gateway itself aborts the
    # stream once the upstream has been silent that long.
    stream_ping_interval_s: float = 15.0
    stream_loop_detection: bool = True
    stream_loop_limit: int = 100  # identical consecutive chunks before abort
    stream_coalesce: bool = False  # coalesce TextDeltas under backpressure
    stream_coalesce_max_bytes: int = 8192
    stream_coalesce_max_ms: float = 50.0
    # Mid-stream failover: when an upstream dies after content has flowed,
    # retry on a fallback deployment with the partial output prepended.
    stream_resume: Literal["off", "content_only", "enabled"] = "off"
    stream_resume_max_retries: int = 1  # how many mid-stream resume attempts
    # SSE Last-Event-ID: assign monotonic event ids for client-side resumption.
    #
    # ON by default: the stream journal is on by default too, and a journal
    # whose cursor the client cannot express is useless — with no ``id:`` line
    # on the wire a reconnecting client cannot name the frame it stopped at,
    # so the whole response is replayed and the client applies content it
    # already has a second time (AUDIT #494). The ids cost ~8 bytes a frame.
    stream_event_ids: bool = True
    # Client-gone grace drain: on disconnect, keep pumping upstream for
    # accurate billing. 0 = cancel immediately (current behavior).
    stream_grace_drain_s: float = 0.0
    # Concurrency ceiling per deployment. None (the default) is uncapped, which
    # is today's behaviour; a deployment's own ``wiwi_params.max_inflight``
    # overrides this.
    max_inflight: int | None = None
    # Retry-After advertised when every candidate is shedding. Deliberately
    # short: a slot frees as soon as any in-flight request returns.
    inflight_retry_after_s: float = 1.0
    # Lane name -> share of a deployment's concurrency that lane may hold.
    # Shares partition concurrency, so they must sum to at most 1.0.
    priority_lanes: dict[str, float] = Field(default_factory=dict)
    default_lane: str = "bulk"
    # Pin a client session (x-wiwi-session-id) to the deployment that served it,
    # so upstream prompt caches stay warm. Per-process, like the in-memory rate
    # limiter and response cache.
    session_affinity: bool = False
    session_affinity_ttl_s: float = 600.0
    # Prompt-prefix affinity: pin a stable (system prompt + tools) prefix to
    # the deployment that served it, so the provider's own prompt cache keeps
    # hitting. A preference, never a hard binding — cooldown, saturation and
    # an empty pool all fall back to normal WRR.
    prefix_affinity: bool = False
    prefix_affinity_ttl_s: float = 600.0

    @field_validator("priority_lanes")
    @classmethod
    def _lane_shares_are_sane(cls, v: dict[str, float]) -> dict[str, float]:
        """Reject lane shares that partition nothing or over-subscribe.

        A share of 0 or >1 is a typo that would read as "no capacity" or "more
        than all of it". Shares summing above 1.0 is the more dangerous shape: it
        reads like a weighting scheme, so every lane would be admitted at full
        capacity and the lane boundary would silently never bind. Under-
        subscription is legitimate — it leaves the top lane headroom for burst.
        """
        if not v:
            return v
        for name, share in v.items():
            if not name or not 0 < share <= 1:
                msg = (
                    f"priority_lanes[{name!r}]={share}: share must be in (0, 1]")
                raise ValueError(msg)
        total = sum(v.values())
        if total > 1.0 + 1e-9:
            msg = (
                f"priority_lanes shares sum to {total:.3f} > 1.0: lanes partition"
                " concurrency, they do not create it")
            raise ValueError(msg)
        return v

    # Prometheus /metrics endpoint
    prometheus_enabled: bool = False
    prometheus_path: str = "/metrics"

    @field_validator(
        "num_retries", "allowed_fails", "key_max_consecutive_fails",
        "stream_resume_max_retries", "stream_loop_limit",
    )
    @classmethod
    def _resilience_knobs_must_not_be_negative(cls, v: int, info) -> int:
        """Reject a NEGATIVE resilience knob instead of silently degrading.

        These feed the same retry/cooldown control loop, and a negative value
        has no sensible meaning at all — each one names a count of attempts
        or failures.

        * ``num_retries: -1`` makes ``range(num_retries + 1)`` EMPTY
          (``router.py``), so the retry loop never runs and every request
          falls through to "no healthy deployment" — a 503 on every call
          from a single typo in the YAML.
        * ``allowed_fails: -1`` cools a deployment on its first failure
          (``if len(recent) >= allowed_fails`` is true immediately).
        * ``key_max_consecutive_fails: -1`` retires a key on its first
          error (``err_count >= key_max_consecutive_fails``).
        * ``stream_loop_limit: -1`` fires the loop detector on the first
          chunk.
        * ``stream_resume_max_retries: -2`` makes the mid-stream resume
          loop's range empty, so resume never runs.

        **Zero is NOT rejected**, because zero is a legitimate setting for
        every one of them and is used as such:

        * ``num_retries: 0`` means "spend no deployment twice" — the
          retry loop still runs ``max(num_retries + 1, 2)`` attempts
          (AUDIT #597), but the second one is only reachable when the
          first deployment's own pool still has a usable key: a ``429`
          with a ``Retry-After`` cools the credential, not the
          deployment, so failing over to a sibling key is part of the
          first try, not a retry. No fallback group is entered, and no
          key is contacted twice: the extra attempt is dropped when the
          only pick is a key that already failed this request
          (AUDIT #627). This is the common test
          configuration and a sane production choice.
        * ``allowed_fails: 0`` / ``key_max_consecutive_fails: 0`` retire on
          the first failure, which is a coherent (if strict) policy.
        * ``stream_loop_limit: 0`` DISABLES loop detection — the
          ``LoopDetector`` documents ``limit <= 0`` as "detection off", and
          ``stream_loop_detection: false`` is the same switch.
        * ``stream_resume_max_retries: 0`` disables the mid-stream resume
          path, which is what ``stream_resume: off`` means.

        The sibling validators on ``DeploymentParams``
        (``_limits_must_be_positive``) and ``KeyDef``
        (``_weight_positive``) reject zero as well — but those knobs are
        LIMITS, where zero means "no requests allowed" and the code
        treats a falsy limit as "no cap", so zero there is a silent no-op
        (AUDIT #101). These knobs are COUNTS of attempts, where zero is
        meaningful, so the rule is "not negative" rather than "positive"
        (AUDIT #382).
        """
        if v < 0:
            msg = (
                f"{info.field_name} must not be negative (got {v}); "
                "0 is a valid value for this knob")
            raise ValueError(msg)
        return v

    @field_validator("prometheus_path")
    @classmethod
    def _prometheus_path_is_literal(cls, v: str) -> str:
        """Reject a path FastAPI cannot register as a literal route.

        ``create_app`` mounts this value with ``@app.get(metrics_path)``, so a
        non-literal path (a path parameter such as ``/metrics/{job}``, a
        duplicate param, an unknown convertor) or one without a leading slash
        (``metrics``, registered as a *host* pattern by Starlette) either
        raises at route registration — the whole gateway fails to boot on a
        config typo — or silently serves something other than ``/metrics``.
        Validate here, where the operator still gets a readable error naming
        the offending value (AUDIT #172).
        """
        if not v.startswith("/"):
            msg = (
                f"router_settings.prometheus_path must start with '/': {v!r} "
                "(e.g. \"/metrics\"); FastAPI cannot register it as a route")
            raise ConfigError(msg)
        if "{" in v or "}" in v:
            msg = (
                f"router_settings.prometheus_path must be a literal path with "
                f"no path parameters: {v!r}")
            raise ConfigError(msg)
        return v

    # Cycle rotation: every N successful requests served by the same provider
    # or the same key, force the WRR cursor to advance so traffic actually
    # rotates, not just spreads by weight.  Set to 0 to disable the cadence
    # and keep weight-driven WRR only.
    cycle_every_n: int = 3
    # Failover policy: "any_error" rotates to the next key on any non-200
    # (counting consecutive fails so we can still permanently retire a key
    # after a sustained auth failure); "standard" keeps the historical
    # 429/5xx-only cooldown behaviour. With no other live key to rotate to,
    # "any_error" leaves the failed key alone for a deployment fault
    # (408/5xx/529): that is charged to the deployment, as in "standard"
    # (AUDIT #627).
    failover_mode: Literal["any_error", "standard"] = "any_error"
    # Consecutive failures before a key is permanently retired.  Only
    # relevant in "any_error" mode.  401/403 count twice.
    key_max_consecutive_fails: int = 5
    # Durable stream journal: encoded SSE frames are appended to a per-request
    # JSONL file so a client that reconnects with ``x-wiwi-stream-id`` +
    # ``Last-Event-ID`` can replay content even after a wiwi restart. Journals
    # older than the TTL are swept at startup and opportunistically at finish.
    stream_journal_enabled: bool = True
    stream_journal_dir: str = ".wiwi/journals"
    stream_journal_ttl_s: float = 600.0  # per docs: a few minutes per request id
    stream_journal_max_bytes: int = 1_048_576  # per-journal byte cap


class RealtimeSettings(BaseModel):
    """Realtime WebSocket surface (``WS /v1/realtime``, spec E).

    Off by default: a gateway that has never been asked to carry a
    bidirectional session should not be holding one open. Turning it on grants
    nothing by itself — the upstream target comes from the adapter contract's
    ``realtime_url(base_url)`` method (``providers/base.py``), and a provider
    whose adapter derives no URL is refused with a 501, so a chat-only
    deployment is unaffected either way.
    """

    enabled: bool = False
    # Accept the virtual key as a ``?key=`` query parameter. Off by default:
    # a query string lands in proxy logs, browser history and access logs, so
    # this trades credential hygiene for compatibility with clients (notably
    # browser WebSocket) that cannot set an Authorization header.
    allow_key_in_query: bool = False
    # Close a session that has seen no traffic in either direction for this
    # long. A realtime session is idle far more often than it is busy.
    idle_timeout_s: float = 300.0
    # Absolute lifetime cap. A forgotten socket must not hold a deployment's
    # concurrency slot forever; the client is expected to reconnect.
    max_session_s: float = 3600.0


class CacheSettings(BaseModel):
    """Exact-match response cache (docs/CORE.md §6). Non-streaming requests
    only; keyed on normalized IR so dialect differences that decode to the
    same canonical request share entries. Off by default.

    ``max_entries`` was 256: small enough that a shared gateway evicted live
    entries almost immediately under any real traffic. 1024 keeps the memory
    footprint bounded (an entry is the encoded response body) while giving a
    multi-tenant deployment a usable hit rate; operators with a tighter memory
    budget can lower it, and a Redis backend ignores the cap entirely.
    """
    enabled: bool = False
    ttl_s: float = 3600.0
    max_entries: int = 1024
    # Request header that forces a cache bypass for one call (and skips
    # singleflight and the semantic cache for that call too).
    bypass_header: str = "x-wiwi-no-cache"
    # Byte budget for the in-memory backend (0 = only max_entries applies).
    # Bounds RAM when cached completions are long. Oversized single entries
    # above max_bytes are not stored.
    max_bytes: int = 0
    # Stale-while-revalidate grace window in seconds (0 = off). Entries older
    # than ttl_s but within ttl_s + stale_grace_s are served immediately as
    # `x-wiwi-cache: STALE` and refreshed once in the background.
    stale_grace_s: float = 0.0
    # XFetch probabilistic early refresh (off by default). Recomputes a fresh
    # entry shortly before TTL expiry instead of letting a hot key expire
    # synchronously for everyone; uses the observed average fill latency.
    xfetch_enabled: bool = False
    xfetch_beta: float = 1.0
    # Compress Redis payload bodies >= this many bytes with zlib (0 disables).
    # Pure stdlib — no new dependency; uncompressed entries still decode.
    compress_min_bytes: int = 1024
    # Semantic cache (off by default): serves a cached answer when an incoming
    # prompt's embedding is at least semantic_threshold cosine-similar to a
    # previous prompt's, scoped to the same virtual key + surface + group and
    # admitted by is_cacheable_request. Requires an OpenAI-compatible
    # /embeddings endpoint and response caching enabled.
    semantic_enabled: bool = False
    semantic_threshold: float = 0.96
    semantic_max_entries: int = 256
    semantic_base_url: str = ""
    semantic_api_key: str = ""
    semantic_embedding_model: str = ""
    semantic_timeout_s: float = 10.0


class HealerSettings(BaseModel):
    """HealthHealer (wiwi/core/recovery.py): background service that probes
    cooling/invalid keys and cooled deployments with a 1-token completion and
    restores them early into a probation state. Probes spend real provider
    money, so this is off by default (same opt-in ethos as CacheSettings)."""
    enabled: bool = False
    tick_s: float = 30.0            # sweep cadence
    probe_timeout_s: float = 10.0
    max_probes_per_sweep: int = 8   # blast-radius cap per tick
    min_probe_interval_s: float = 30.0  # earliest re-probe of the same target
    probe_backoff_base_s: float = 60.0  # per-target circuit base on failed probes
    probe_backoff_cap_s: float = 3600.0
    probes_to_restore: int = 2      # consecutive healthy probes before restore
    # WRR weight multiplier applied while a key is on probation. It is
    # unvalidated-adjective by design *except* for the degenerate range: at `0`
    # the key accumulates a zero increment every round and can never be picked,
    # so it can never graduate (graduation is driven by `on_result(key, 200)`);
    # a negative value is worse and actively deprioritises it. Clamp to (0, 1]
    # so a healer-restored key is always reachable (AUDIT #238).
    probation_weight: float = 0.5

    @field_validator("tick_s", "probe_timeout_s")
    @classmethod
    def _healer_timing_must_be_positive(cls, v: float, info) -> float:
        """Reject a zero/negative sweep cadence or probe timeout.

        These gate real provider spend, so the degenerate values are refused
        rather than clamped (AUDIT #383). ``tick_s: 0`` makes the sweeper's
        ``wait_for(self._stop.wait(), timeout=0)`` return immediately every
        iteration — a tight busy-loop that probes every cooling deployment
        with a paid 1-token completion as fast as the loop runs, starting the
        instant the process boots. A non-positive ``probe_timeout_s`` makes
        every probe time out, which reads as "still sick" forever.
        """
        if not v > 0:
            msg = (
                f"{info.field_name} must be greater than 0 (got {v}); the "
                "healer probes spend real provider money, so a zero cadence "
                "or timeout is never meaningful")
            raise ValueError(msg)
        return v

    @field_validator("max_probes_per_sweep", "probes_to_restore")
    @classmethod
    def _healer_counts_must_be_at_least_one(cls, v: int, info) -> int:
        """Reject a count that disables its own guard.

        ``max_probes_per_sweep: 0`` silently probes nothing (the healer looks
        dead while ``enabled``); ``probes_to_restore: 0`` satisfies
        ``streak >= probes_to_restore`` on the FIRST healthy probe, so a key
        that intermittently 401s returns to rotation on one lucky probe — the
        premature restore the streak exists to prevent (AUDIT #383).
        """
        if v < 1:
            msg = (
                f"{info.field_name} must be at least 1 (got {v}); 0 disables "
                "the guard it exists to provide")
            raise ValueError(msg)
        return v

    @field_validator("min_probe_interval_s", "probe_backoff_base_s",
                     "probe_backoff_cap_s")
    @classmethod
    def _healer_intervals_must_not_be_negative(cls, v: float, info) -> float:
        """Reject a negative interval.

        Zero stays legal — it means "no minimum interval", a coherent choice
        for a fast environment (and what the tests use) — but a negative
        window is meaningless arithmetic inside ``CircuitBreaker.trip`` and
        would make every target immediately due again.
        """
        if v < 0:
            msg = (
                f"{info.field_name} must not be negative (got {v}); 0 means "
                "no minimum interval")
            raise ValueError(msg)
        return v

    @field_validator("probation_weight")
    @classmethod
    def _probation_weight_reachable(cls, v: float) -> float:
        if not v > 0:
            return 0.01
        if v > 1:
            return 1.0
        return v

class GeneralSettings(BaseModel):
    master_key: str = ""
    database_url: str = "sqlite+aiosqlite:///wiwi.db"
    redis_url: str = ""
    # Ceiling on live virtual keys per owner. Without it a user can mint
    # unbounded keys and rotate around any per-key budget or rate limit, making
    # those controls advisory. Applies to every real account, admins included;
    # only the synthetic master (no ``users`` row) mints un-owned keys.
    max_keys_per_user: int = 50
    # Postgres connection pool. The defaults used to be hard-coded at 5/10,
    # which is small once the log pump, spend settlement, stats reads and
    # request admission all share the pool. Kept configurable so a busy
    # deployment can raise it without a code change; SQLite ignores these.
    db_pool_size: int = 10
    db_max_overflow: int = 20
    db_pool_recycle_s: float = 300.0
    # Set when several gateway processes share one database. Startup normally
    # clears every ``budget_reserved`` row to reclaim a crashed process's
    # stranded reservation; in a shared database that also erases a *live*
    # sibling's in-flight reservations, inflating headroom. In shared mode the
    # reset is limited to rows older than ``reservation_stale_s``.
    shared_database: bool = False
    reservation_stale_s: float = 600.0
    # Reverse-proxy peers whose ``X-Forwarded-*`` headers may be trusted: the
    # ``X-Forwarded-For`` used to key rate-limit/abuse throttles *and* the
    # ``X-Forwarded-Proto`` that decides the session cookie's ``Secure`` flag
    # and the scheme of OAuth callback URLs, for TLS that terminates at an
    # external proxy (e.g. ["127.0.0.1/32", "10.0.0.0/8"]). Empty (default)
    # trusts neither, so an attacker cannot mint a fresh throttle bucket by
    # rotating the header (AUDIT #73).
    trusted_proxies: list[str] = Field(default_factory=list)
    # What a virtual key's max_budget means when the resolved model has no
    # pricing row (AUDIT #323). ``CostEngine`` prices a missing entry at $0,
    # and ``update_spend`` treats a non-positive charge as success — so on the
    # default, every unpriced model bypassed every budget forever, silently.
    #   "warn"       back-compat: serve, mark unpriced (metadata + request log)
    #   "admit"      serve with no signal at all — pre-#323 behaviour, but named
    #   "reject"     fail closed: 503 until an admin prices the model
    unpriced_model_policy: Literal["warn", "admit", "reject"] = "warn"

    @field_validator("trusted_proxies", mode="before")
    @classmethod
    def _proxies_from_string(cls, v: Any) -> Any:
        """Accept a comma/whitespace-separated string as a list.

        This is how the setting is declared in ``wiwi.yaml.example``
        (``trusted_proxies: os.environ/WIWI_TRUSTED_PROXIES``), matching every
        other env-backed scalar, so a container can turn the TLS-proxy
        handling on without shipping its own config file.  Unset or blank
        yields ``[]`` — the fail-closed default.
        """
        if isinstance(v, str):
            return _split_env_list(v)
        return v

    @field_validator("max_keys_per_user")
    @classmethod
    def _key_cap_sane(cls, v: int) -> int:
        if v < 1:
            msg = "max_keys_per_user must be >= 1"
            raise ValueError(msg)
        return v


    @field_validator("database_url")
    @classmethod
    def _db_url_default(cls, v: str) -> str:
        """Treat empty string as unset so the SQLite default applies."""
        return v or "sqlite+aiosqlite:///wiwi.db"


class WiwiSettings(BaseModel):
    drop_params: bool = True
    max_request_body_mb: int = 50
    store_prompts_in_spend_logs: bool = False
    # -- performance knobs ---------------------------------------------------
    # Batched spend settlement. A virtual-key request used to issue two DB
    # writes (release the admission reservation, then charge). The buffer
    # aggregates both per key and flushes on a bounded interval; the
    # reservation stays in the DB until the flush, so a crash fails closed
    # (the unflushed charge is lost, bounded by the interval and caps below).
    # Off by default: it changes the failure model and makes spend visible to
    # admission up to one flush interval late. Enable when the write path, not
    # the upstream, is the throughput bottleneck.
    spend_batching_enabled: bool = False
    spend_flush_interval_ms: int = 250
    spend_flush_max_pending: int = 1000
    spend_flush_max_dollars_per_key: float = 1.0
    # Concurrent identical non-streaming requests share one upstream call.
    # Off by default: it changes billing (one charge for N served requests)
    # and should only be enabled once the operator accepts that trade.
    singleflight_enabled: bool = False
    singleflight_max_flights: int = 2048
    singleflight_max_waiters: int = 64
    # Encoded tool-schema memoization (CPU on the request path).
    tool_schema_cache_entries: int = 256
    # Outbound HTTP pool. httpx's defaults (100 total / 20 keepalive) are low
    # for a gateway fanning many concurrent streams to one provider.
    http_max_connections: int = 200
    http_max_keepalive_connections: int = 40
    http_keepalive_expiry_s: float = 30.0
    # Emit ``x-wiwi-timings`` (per-stage milliseconds) on responses so
    # bench.py can attribute latency instead of guessing. Off by default:
    # the marks cost a handful of monotonic() calls per request.
    perf_timings: bool = False
    # Responses-API state. With ``store_responses`` False the surface behaves as
    # it did before persistence existed: the field is accepted, nothing is saved,
    # and ``previous_response_id`` 404s. ttl_s <= 0 keeps rows forever.
    store_responses: bool = True
    response_store_ttl_s: float = 86400.0
    """Seconds between stored-responses TTL sweeps. 0 disables the background
    sweeper entirely (expiry stays enforced on read). An idle store issues no
    SQL between puts, so on a scale-to-zero Postgres (Neon) this cadence only
    costs compute while rows are actually expiring (AUDIT #604)."""
    response_store_sweep_interval_s: float = 300.0
    """Prune request_logs older than this many days. 0 = keep forever.

    Pruning rolls the doomed rows into ``request_rollups`` first, so totals,
    token counts, cost and percentiles survive the delete."""
    log_retention_days: int = 30
    """Hard cap on raw ``request_logs`` rows. 0 = unlimited.

    The newest N rows are kept verbatim (the log table the console shows) and
    everything older is rolled into ``request_rollups`` and deleted, so the
    per-request detail is bounded while every aggregate stays complete. This
    is the knob that actually bounds storage on a busy gateway: the day-based
    retention above can still leave millions of rows in one day."""
    log_max_rows: int = 10000
    """Seconds between cap/retention sweeps. 0 disables the periodic sweep, in
    which case both run only at startup."""
    log_prune_interval_s: float = 3600.0
    host: str = "0.0.0.0"
    port: int = 4000
    # Absolute public base URL (scheme + host, no trailing slash) when the
    # gateway sits behind a proxy — e.g. "https://wiwi.example.com". When set,
    # it is the ONLY origin used to build OAuth callback URLs and
    # X-Forwarded-* headers are ignored. Unset falls back to the request's own
    # Host header (never X-Forwarded-Host) so an attacker cannot point an
    # OAuth callback at their own origin.
    public_url: str = ""

    @field_validator("response_store_sweep_interval_s")
    @classmethod
    def _response_sweep_interval_must_not_be_negative(cls, v: float) -> float:
        """0 is the documented "no background sweeper" switch; a negative
        interval would make ``asyncio.sleep`` raise inside the loop."""
        if v < 0:
            msg = (
                f"response_store_sweep_interval_s must not be negative (got {v}); "
                "0 disables the background sweeper")
            raise ValueError(msg)
        return v


class TelemetrySettings(BaseModel):
    """OTLP trace export. Off unless a collector is configured.

    Free when disabled: the facade degrades to a no-op both when ``enabled`` is
    false and when the ``[otel]`` extra is absent, so tracing can never become a
    serving dependency.
    """

    enabled: bool = False
    endpoint: str = ""            # e.g. http://localhost:4318/v1/traces
    service_name: str = "wiwi"
    sample_ratio: float = 1.0     # 0..1, applied to trace roots only
    # Per-export bound. The OTLP/HTTP exporter is synchronous and retries a
    # dead collector; without a cap a single unreachable endpoint can hold a
    # batch for tens of seconds and delay process shutdown.
    export_timeout_s: float = 10.0
    headers: dict[str, str] = Field(default_factory=dict)


class WiwiConfig(BaseModel):
    providers: list[ProviderDef] = Field(default_factory=list)
    model_list: list[ModelEntry] = Field(default_factory=list)
    router_settings: RouterSettings = Field(default_factory=RouterSettings)
    general_settings: GeneralSettings = Field(default_factory=GeneralSettings)
    wiwi_settings: WiwiSettings = Field(default_factory=WiwiSettings)
    cache_settings: CacheSettings = Field(default_factory=CacheSettings)
    healer: HealerSettings = Field(default_factory=HealerSettings)
    telemetry: TelemetrySettings = Field(default_factory=TelemetrySettings)
    realtime: RealtimeSettings = Field(default_factory=RealtimeSettings)

    @model_validator(mode="after")
    def _fill_provider_timeouts(self) -> WiwiConfig:
        """Resolve unset per-provider timeouts from ``router_settings.timeout``.

        ``Router`` copies ``ProviderDef.timeout_s`` into ``ProviderAccount``,
        which the gateway reads as ``dep.timeout or dep.provider.timeout_s``.
        Left optional, the gateway's ``or`` would pass ``None`` to httpx —
        "no timeout at all" — so the fallback is resolved here, once, rather
        than at every call site.
        """
        for p in self.providers:
            if p.timeout_s is None:
                p.timeout_s = self.router_settings.timeout
        return self

    @model_validator(mode="after")
    def _model_refs_exist(self) -> WiwiConfig:
        names = {p.name for p in self.providers}
        # alias_id must be unique across providers so cross-provider pool
        # resolution is unambiguous.
        seen_alias: dict[str, str] = {}
        for p in self.providers:
            if p.alias_id is None:
                continue
            prior = seen_alias.get(p.alias_id)
            if prior is not None:
                msg = (
                    f"alias_id {p.alias_id!r} is used by both provider"
                    f" {prior!r} and {p.name!r}")
                raise ValueError(msg)
            # An alias that equals another provider's *name* would capture it:
            # ``resolve_group`` resolves a literal group name to the alias
            # target, and the deps view exposes providers under their own
            # names, so ``alias_id: p2`` on p1 made p2 unreachable by name.
            # Aliasing yourself is legal (both spellings mean the same
            # account).
            if p.alias_id != p.name and p.alias_id in names:
                msg = (
                    f"alias_id {p.alias_id!r} on provider {p.name!r} equals"
                    f" the name of another provider — rename one of them")
                raise ValueError(msg)
            seen_alias[p.alias_id] = p.name
        for entry in self.model_list:
            if entry.wiwi_params.provider not in names:
                msg = (
                    f"model {entry.model_name!r} references unknown provider"
                    f" {entry.wiwi_params.provider!r}")
                raise ValueError(msg)
        return self


def load_config(path: str | Path) -> WiwiConfig:
    p = Path(path)
    if not p.exists():
        msg = f"config file not found: {p}"
        raise ConfigError(msg)
    # ``p.read_text()`` sits INSIDE this try, so an unreadable path raised its own
    # OSError out of here: pointing --config at a directory gave
    # ``IsADirectoryError``, a root-owned wiwi.yaml read by the non-root
    # container user gave ``PermissionError``. Both escaped as a raw Python
    # traceback, because the CLI (main.py) catches only ``ConfigError`` and turns
    # that into a clean ``wiwi: config error: …`` line (AUDIT #392). Fold every
    # I/O failure into the same error type the caller already knows how to
    # report; the missing-file case above stays separate so its message keeps
    # naming the more likely cause first.
    try:
        raw = yaml.safe_load(p.read_text()) or {}
    except OSError as e:
        msg = f"cannot read config file {p}: {e}"
        raise ConfigError(msg) from e
    except yaml.YAMLError as e:
        msg = f"invalid YAML in {p}: {e}"
        raise ConfigError(msg) from e
    if not isinstance(raw, dict):
        msg = f"{p} must contain a YAML mapping at top level"
        raise ConfigError(msg)
    return _validate(raw)

def load_config_from_string(raw_yaml: str) -> WiwiConfig:
    """Load config from inline YAML (for WIWI_CONFIG env var in containers)."""
    try:
        raw = yaml.safe_load(raw_yaml) or {}
    except yaml.YAMLError as e:
        msg = f"invalid YAML in WIWI_CONFIG: {e}"
        raise ConfigError(msg) from e
    if not isinstance(raw, dict):
        msg = "WIWI_CONFIG must contain a YAML mapping at top level"
        raise ConfigError(msg)
    return _validate(raw)


def _key_env_vars(raw: dict) -> dict[str, list[str]]:
    """Env var names referenced by each provider's ``keys[].key``, by provider.

    Captured *before* interpolation: ``_interpolate`` replaces
    ``os.environ/NAME`` with the resolved value, so the name is gone by the
    time the empty-key filter runs. This is what lets the filter name the
    variable an operator mistyped (AUDIT #182).
    """
    out: dict[str, list[str]] = {}
    providers = raw.get("providers")
    if not isinstance(providers, list):
        return out
    for p in providers:
        if not isinstance(p, dict):
            continue
        keys = p.get("keys")
        if not isinstance(keys, list):
            continue
        names = [k["key"][len("os.environ/"):] for k in keys
                 if isinstance(k, dict) and isinstance(k.get("key"), str)
                 and k["key"].startswith("os.environ/")]
        if names:
            out[str(p.get("name", ""))] = names
    return out


def _validate(raw: dict) -> WiwiConfig:
    try:
        key_envs = _key_env_vars(raw)
        data = _interpolate(raw)
        # Filter out providers whose keys resolved to empty strings (env vars
        # not set) and model entries that reference those removed providers.
        # This lets the example config load in a fresh container where most
        # provider API keys are absent — only providers with real keys activate.
        # Providers explicitly declared with keys: [] still raise a validation
        # error — only keys that were present but resolved to "" are filtered.
        #
        # The filter stays lenient (the shipped wiwi.yaml.example declares
        # eleven optional providers), but it is no longer SILENT: a dropped
        # provider — and the env var each of its keys resolved from — is
        # logged, because a one-character typo in an ``os.environ/NAME``
        # reference otherwise deletes the provider and every model it served,
        # and the resulting ``404 model not found`` reads as a routing problem
        # rather than a config one (AUDIT #182).
        providers = data.get("providers", [])
        if isinstance(providers, list):
            survivors: list[dict] = []
            removed_names: set[str] = set()
            for p in providers:
                if not isinstance(p, dict):
                    continue
                keys = p.get("keys", [])
                pname = str(p.get("name", ""))
                if not isinstance(keys, list) or len(keys) == 0:
                    # keys: [] or missing — let Pydantic raise the validation error
                    survivors.append(p)
                    continue
                real_keys = [
                    k for k in keys
                    if isinstance(k, dict) and str(k.get("key", "")).strip()
                ]
                if real_keys:
                    p["keys"] = real_keys
                    survivors.append(p)
                else:
                    removed_names.add(pname)
                    log.warning("provider_dropped_no_key",
                                provider=pname,
                                env_vars=key_envs.get(pname, []),
                                reason="every key resolved to an empty value")
            data["providers"] = survivors
            model_list = data.get("model_list", [])
            if isinstance(model_list, list):
                data["model_list"] = [
                    m for m in model_list
                    if isinstance(m, dict)
                    and isinstance(m.get("wiwi_params"), dict)
                    and m["wiwi_params"].get("provider", "") not in removed_names
                ]
        return WiwiConfig.model_validate(data)
    except ConfigError:
        raise
    except Exception as e:  # pydantic.ValidationError and friends
        loc = getattr(e, "errors", list)()
        first = loc[0] if loc else {}
        where = ".".join(str(x) for x in first.get("loc", []))
        msg = f"invalid config at '{where or '<root>'}': {first.get('msg', e)}"
        raise ConfigError(msg) from e

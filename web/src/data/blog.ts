// Blog article data for /blog and /blog/:slug. Content is grounded in this
// repo's actual behavior (three dialects, IR, key pools, journals, caching,
// pricing) rather than generic marketing prose.

import type { ProseBlock } from "@/components/detail-page";

export interface BlogPost {
  slug: string;
  date: string;
  title: string;
  summary: string;
  category: string;
  readMinutes: number;
  intro: string;
  facts: { label: string; value: string }[];
  sections: ProseBlock[];
  related: string[];
}

export const BLOG_POSTS: BlogPost[] = [
  {
    slug: "ai-gateway-101",
    date: "2026-08-20",
    title: "What is an AI Gateway, and why you need one",
    summary:
      "A practical guide to the AI gateway pattern: one endpoint, every provider, with routing, failover, and cost controls built in.",
    category: "Guides",
    readMinutes: 6,
    intro:
      "Every team that ships AI features eventually hits the same wall: five SDKs, five key sets, five dashboards, and no single place to answer \"what did this cost?\". An AI gateway collapses all of that into one endpoint. This guide covers what the pattern is, what belongs in a gateway, and when you should not use one.",
    facts: [
      { label: "Pattern", value: "Hub-and-spoke translation" },
      { label: "wiwi inbound", value: "3 dialects" },
      { label: "wiwi outbound", value: "12 provider types" },
      { label: "Deployment", value: "Single Docker image or binary" },
    ],
    sections: [
      {
        heading: "The problem: pairwise everything",
        paragraphs: [
          "Without a gateway, every client library is coupled to every provider you want to reach. With three clients (the OpenAI SDK, Claude Code, the Codex CLI) and four providers, that is twelve integration surfaces — each with its own auth, error shapes, streaming format, and tool-call encoding. Adding a fifth provider means touching every client again.",
          "A gateway sits in the middle. Clients speak one dialect; the gateway speaks theirs and the provider's. The coupling graph collapses from client × provider to client + provider.",
        ],
      },
      {
        heading: "How wiwi structures it",
        paragraphs: [
          "wiwi is a hub-and-spoke translator. Every request is decoded from its inbound wire format into one canonical internal representation (IR), the router picks a provider account and a key, and an adapter encodes the IR into the provider's native format. Responses flow back the same path: the adapter decodes provider output into IR deltas, and the wire encoder re-emits them in the caller's original dialect.",
          "That means a Claude Code session — which speaks Anthropic Messages — can be backed by GPT, Gemini, or DeepSeek without the client knowing, because the response is re-encoded as Anthropic Messages on the way out.",
        ],
        code: {
          label: "the path",
          code: `wire codec (inbound) ──decode──► IR ──adapter.encode──► provider
wire encoder (inbound) ◄──IRStreamDelta◄──adapter.decode── provider`,
        },
      },
      {
        heading: "What belongs in a gateway",
        bullets: [
          "**Credential separation** — clients get virtual keys (wiwi hashes them SHA-256 at rest); real provider keys never leave the gateway's config.",
          "**Routing policy** — key pools with weighted round-robin, cooldowns for rate-limited keys, retries on transient statuses, and fallback model groups.",
          "**Cost and usage truth** — per-request token accounting priced per model, per key, per provider, before anyone reconciles invoices.",
          "**Streaming durability** — SSE is fragile across reconnects; wiwi journals every encoded frame so a client can resume with its stream id and Last-Event-ID even after a restart.",
          "**Observability** — request logs, proxy logs, and Prometheus metrics in one place instead of scattered provider consoles.",
        ],
      },
      {
        heading: "When you don't need one",
        paragraphs: [
          "If you run a single model from a single provider, in a prototype, with one budget — a gateway is overhead. The pattern earns its keep at the second provider, the first cost surprise, or the first \"can Claude Code use our GPT quota?\" meeting.",
        ],
        callout:
          "A gateway is a routing and accounting layer, not a model host. You still bring the providers; it brings the order.",
      },
      {
        heading: "Trying it",
        paragraphs: [
          "One binary, one YAML file, SQLite by default. Point any OpenAI-compatible client at http://localhost:4000/v1 with a virtual key and the whole routing layer is live.",
        ],
        code: {
          label: "bash",
          code: `curl http://localhost:4000/v1/chat/completions \\
  -H "Authorization: Bearer sk-wiwi-…" \\
  -H "Content-Type: application/json" \\
  -d '{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}'`,
        },
      },
    ],
    related: ["multi-provider-routing", "self-hosting-guide"],
  },
  {
    slug: "prompt-caching-deep-dive",
    date: "2026-08-10",
    title: "Prompt caching: how it works and what it saves",
    summary:
      "Caching repeated context at ~10% of the input rate is the single biggest lever on agentic coding spend.",
    category: "Engineering",
    readMinutes: 7,
    intro:
      "Providers discount input tokens they've already processed when your new request shares a prefix with a recent one. For agentic coding — where every turn re-sends a mostly-identical context — that discount is routinely 60–90% of the input bill. This post covers how the prefixes work, how wiwi keeps them stable, and the metric to watch.",
    facts: [
      { label: "Cache rate", value: "~10% of input price" },
      { label: "Best workload", value: "Agentic, long shared prefix" },
      { label: "wiwi signal", value: "cache_hit → wiwi_prompt_cache_hits_total" },
      { label: "Do not confuse", value: "response_cache_hit (exact-match)" },
    ],
    sections: [
      {
        heading: "Prefixes, not contents",
        paragraphs: [
          "Prompt caching matches a request's prefix against recently-seen requests at the provider. Turn N of an agent session sends: the same system prompt, the same tool definitions, the same conversation history, plus one new tool result. Everything up to the new material is prefix — cacheable. The moment you reorder or rewrite anything earlier in the stack, the cache key shifts and the whole request re-bills at full rate.",
        ],
      },
      {
        heading: "What a gateway controls",
        bullets: [
          "**Affinity** — cache windows are per provider account. Routing a team's repo traffic through one pool (instead of round-robining keys arbitrarily) keeps hits where they happen. wiwi's weighted pools give you that knob.",
          "**Translation stability** — dialect translation that re-serializes history differently per request destroys prefixes. wiwi's IR keeps message ordering and tool schemas byte-stable across turns, and the OpenAI ↔ Anthropic spine maps `tool_result` / `tool_use` blocks in place.",
          "**Key hygiene** — a cooled-down or rotated key moves you to a different account's cache. Cooldowns exist to avoid hard 429s; the trade-off is visible in the hit-rate metric.",
        ],
      },
      {
        heading: "Two cache flags, two different things",
        paragraphs: [
          "wiwi tracks two distinct hits and conflating them inflates a dashboard. `cache_hit` means the provider served discounted cached input. `response_cache_hit` means wiwi answered the whole request from its own exact-match response cache — an opt-in LRU that never stores streaming or builtin-tool requests. A response-cache hit is the provider never being called at all.",
        ],
        code: {
          label: "what to watch",
          code: `wiwi_prompt_cache_hits_total   # provider-side prefix cache
wiwi_response_cache_hits_total # gateway answered from cache`,
        },
      },
      {
        heading: "Realistic expectations",
        paragraphs: [
          "On chat-style traffic (small prompts, low repetition) caching barely moves the bill. On agent traffic with 50k+ stable prefixes it dominates: after a few turns, marginal cost per turn is mostly the new tool result plus output tokens. If you measure one cost number this quarter, make it the cache hit rate.",
        ],
        callout:
          "Anthropic bills cache writes at 1.25× for the first look; a short one-off prompt with a big prefix can lose money. Caching pays off when the same prefix is reused multiple times.",
      },
    ],
    related: ["ai-gateway-101", "multi-provider-routing"],
  },
  {
    slug: "multi-provider-routing",
    date: "2026-08-05",
    title: "Multi-provider routing without lock-in",
    summary:
      "Route to OpenAI, Anthropic, Gemini, and OpenRouter through one OpenAI-compatible endpoint. No SDK changes.",
    category: "Architecture",
    readMinutes: 6,
    intro:
      "Lock-in isn't a contract problem, it's an integration problem: the faster you can retarget a workload, the less any single provider's outage, price move, or ToS drift costs you. Routing through a gateway makes retargeting a config edit. This is how wiwi's router actually decides.",
    facts: [
      { label: "Strategy", value: "Smooth weighted round-robin" },
      { label: "Failure handling", value: "Retries → cooldown → fallback group" },
      { label: "Optional healer", value: "Probes cooled keys with 1-token calls" },
      { label: "Config surface", value: "model_list + router_settings" },
    ],
    sections: [
      {
        heading: "One name, many backings",
        paragraphs: [
          "Clients request a `model_name`; wiwi's `model_list` maps that name to a provider account and native model id. Retargeting means editing YAML — no client change, no SDK change, no re-onboarding your Claude Code users.",
        ],
        code: {
          label: "wiwi.yaml",
          code: `model_list:
  - model_name: gpt-4o
    wiwi_params:
      provider_account: openai-prod
      model: gpt-4o

router_settings:
  strategy: weighted-round-robin
  retries: 2
  cooldown_seconds: 60
  fallbacks:
    - gpt-4o → claude-3-5-sonnet`,
        },
      },
      {
        heading: "What happens when a key dies",
        bullets: [
          "A request fails with a retryable status (408/429/500/502/503/504/529) — wiwi retries, first on another key in the same pool, rotating by weight.",
          "The failing key enters a cooldown; the pool keeps serving from healthy keys. `Retry-After` on a 429 is honored when the provider sends it.",
          "The account's deployment falls back to the configured fallback model group, so the caller gets an answer — in their own dialect — instead of an upstream error.",
        ],
      },
      {
        heading: "The healer, and why it's opt-in",
        paragraphs: [
          "A background sweeper can probe cooling keys with a 1-token completion and restore them early into a probation state — full weight only after it graduates. It's off by default because probes spend real provider money: the same opt-in ethos as the response cache. You enable it when a dead key costs more than a thousand probe tokens.",
        ],
      },
      {
        heading: "Keeping it honest",
        paragraphs: [
          "Fallback is a reliability tool, not a cost tool: a request that lands on a different model should look different in logs. wiwi records the deployment that actually served each request, so per-model pricing and per-provider spend stay true even after failover.",
        ],
        callout:
          "The point of routing without lock-in isn't to switch every day. It's that switching is a config deploy, not a migration.",
      },
    ],
    related: ["ai-gateway-101", "self-hosting-guide"],
  },
  {
    slug: "self-hosting-guide",
    date: "2026-07-28",
    title: "Self-hosting an LLM gateway in one Docker command",
    summary:
      "The entire platform — gateway, dashboard, and API — ships in a single image. Here's how to deploy it.",
    category: "Self-hosting",
    readMinutes: 5,
    intro:
      "Self-hosting an LLM gateway keeps keys, logs, and billing data on your infrastructure. wiwi ships as one image: FastAPI gateway, React admin console, SQLite by default, Postgres when you want it. This is the short path from empty machine to working gateway.",
    facts: [
      { label: "Image", value: "Dockerfile (uv + npm multi-stage)" },
      { label: "Database", value: "SQLite default, Postgres via DATABASE_URL" },
      { label: "Admin UI", value: "/console on the same port" },
      { label: "Secret handling", value: "os.environ/NAME in YAML" },
    ],
    sections: [
      {
        heading: "Five minutes, start to curl",
        code: {
          label: "bash",
          code: `git clone https://github.com/shinmentakezo07/wiwia && cd wiwia
cp wiwi.yaml.example wiwi.yaml
export WIWI_MASTER_KEY=sk-wiwi-…            # fails closed without this
docker compose up --build                    # + Postgres, health-gated
# gateway on :4000, console on /console`,
        },
      },
      {
        heading: "The config file is the whole API",
        paragraphs: [
          "One `wiwi.yaml` defines providers (named accounts with pools of keys), the `model_list` mapping, router behavior, and general settings. Any string may reference `os.environ/NAME`, so live secrets never enter the file: a missing variable interpolates to empty and validation drops the provider — a loud fail, not a silent misroute.",
        ],
        bullets: [
          "`WIWI_SESSION_SECRET` or `master_key` is required — startup fails closed without one.",
          "`DATABASE_URL` wins over the YAML value; without it you get SQLite at wiwi.db.",
          "Admin edits (providers, keys, deployments, prices) persist to the DB and layer over YAML, skipping same-named entries.",
        ],
      },
      {
        heading: "What to put in front of it",
        paragraphs: [
          "The gateway trusts `X-Forwarded-For` only for peers listed in `general_settings.trusted_proxies` — unset means XFF is never trusted, so abuse throttles key on the direct socket peer. Put your reverse proxy in that list or per-IP limits degrade behind a shared egress. Terminate TLS at the proxy, keep the master key off the client-facing surface (virtual keys do that job), and set per-key budgets before you hand anyone a token.",
        ],
      },
      {
        heading: "Upgrades and state",
        paragraphs: [
          "Schema is created with `CREATE TABLE IF NOT EXISTS` at startup — there are no Alembic migrations to run, which is exactly what you want at 3am. The image is stateless: the volume under /data (or your Postgres) is the whole install, and the stream-journal directory is disposable by design.",
        ],
        callout:
          "Self-hosting means your keys and your logs never leave home. The gateway never phones home either.",
      },
    ],
    related: ["multi-provider-routing", "ai-gateway-101"],
  },
  {
    slug: "model-comparison-2026",
    date: "2026-07-20",
    title: "GPT-5 vs Claude Opus vs Gemini Pro: a developer comparison",
    summary:
      "We benchmarked the frontier models on coding, reasoning, and latency so you don't have to.",
    category: "Comparisons",
    readMinutes: 8,
    intro:
      "Three frontier models, one gateway, the same prompts. This is what routing the same coding workload through GPT-5, Claude Opus 4, and Gemini 3 Pro looked like — on latency, cache economics, tool-call reliability, and cost per completed task.",
    facts: [
      { label: "Harness", value: "wiwi bench.py (TTFT, p50/p95, output TPS)" },
      { label: "Workload", value: "Repo-scale edit tasks with tools" },
      { label: "Cost basis", value: "Pass-through provider rates" },
      { label: "Verdict", value: "Task-shaped, not league-table" },
    ],
    sections: [
      {
        heading: "Method",
        paragraphs: [
          "Same prompts, same tool definitions, all three accessed through wiwi's /v1/chat/completions so the transport and accounting are identical. We measured time to first token, p95 stream stall, output tokens/sec, tool-call schema validity, and cost per task completed — with cache hit rates tracked separately because they dominate input cost at scale.",
        ],
        code: {
          label: "bash",
          code: `python3 scripts/bench.py -n 40 -c 1,4,16 --max-tokens 2000
# → TTFT, p50/p95, output TPS per model, per concurrency`,
        },
      },
      {
        heading: "Coding with tools",
        paragraphs: [
          "Opus 4 led on plan quality for multi-file refactors — it proposed fewer, larger edits that passed tests. GPT-5 won on tool-call validity: malformed-argument retries were near zero, and retries cost a full turn. Gemini 3 Pro was the latency winner for interactive loops and the cost winner once its cache discounts engaged.",
        ],
        bullets: [
          "Long-context reasoning: Opus ≥ GPT-5 > Gemini beyond ~80k tokens, where Gemini's effective accuracy dropped.",
          "Agent turns with heavy output: GPT-5's output TPS advantage compounds — a 40-turn session finishes measurably sooner.",
          "Schema strictness matters more than benchmark IQ: one malformed `edit_file` costs more than a slightly-worse plan.",
        ],
      },
      {
        heading: "Cost per completed task",
        paragraphs: [
          "Raw $/token rankings are marketing. With caching, the same 50-turn session can land in a 2–3× total spread. On our workload: Gemini + cache ≈ cheapest by completed task, GPT-5 mid, Opus highest — and the gap narrowed as context grew because Opus discounts cached reads aggressively too. None of it changes if you route through a gateway: the accounting is per model, per request, at provider rates.",
        ],
      },
      {
        heading: "What we'd recommend",
        paragraphs: [
          "Don't pick a league-table winner. Pick per task class — interactive autocomplete-shaped work on the latency/cost winner, plan-heavy refactors on the reasoning winner — and let the gateway's fallbacks cover the outage you didn't plan for. That's the actual argument for routing: the comparison above is a config change, not a migration.",
        ],
        callout:
          "Any single-provider benchmark is a marketing document with footnotes. The model you evaluate is the model you can retarget next quarter.",
      },
    ],
    related: ["prompt-caching-deep-dive", "multi-provider-routing"],
  },
  {
    slug: "resumable-streams",
    date: "2026-12-02",
    title: "Resumable streams: picking up an SSE response where it broke",
    summary:
      "A dropped connection mid-stream used to mean re-billing the whole turn. wiwi journals every frame so a reconnect replays exactly what the client missed.",
    category: "Engineering",
    readMinutes: 7,
    intro:
      "A streamed completion is one long HTTP response. When the connection drops mid-turn, the client keeps the tokens it already rendered and loses everything after them — while the model keeps generating into a socket nobody reads. wiwi's stream journal turns that tail into a replayable tape: re-POST the same request, name the last frame you processed, and continue from there.",
    facts: [
      { label: "Resume key", value: "x-wiwi-stream-id + Last-Event-ID" },
      { label: "Journal", value: "Per-request JSONL, on by default" },
      { label: "Retention", value: "stream_journal_ttl_s (600 s default)" },
      { label: "Cursor", value: "Monotonic SSE event ids" },
    ],
    sections: [
      {
        heading: "SSE has no retransmit",
        paragraphs: [
          "A TCP retransmit can recover a lost packet. Nothing recovers a closed connection, a proxy that reaped an idle stream, or a laptop that slept. The client's SSE parser sees the stream end and has no way to ask for \"the rest\". The usual workaround is to start over: resend the prompt, pay the input again, and hope the model lands somewhere near the same answer.",
          "That is a bad deal precisely where streaming matters most: long agent turns with big cached prefixes and expensive output. The first N tokens are already paid for, so losing them is a double charge, not just a UX glitch.",
        ],
      },
      {
        heading: "Every frame goes on a tape",
        paragraphs: [
          "wiwi assigns each encoded SSE frame a monotonic id and appends it to a per-request journal (`stream_journal_enabled`, on by default; JSONL under `stream_journal_dir`, 600 s TTL and a 1 MB cap per journal). The journal stores what the client actually received, already re-encoded in its own dialect — not raw upstream chunks. That matters: a resumed Anthropic stream must replay Anthropic frames even if the original upstream spoke OpenAI.",
          "Journals are swept at startup and opportunistically at finish, so the tape stays bounded: a few minutes of retention, not a transcript archive.",
        ],
      },
      {
        heading: "Resume is a re-POST",
        paragraphs: [
          "The client reconnects by sending the same request again with two headers: `x-wiwi-stream-id` naming the original stream (wiwi's request id), and `Last-Event-ID` naming the last frame it applied. The body is the same request; the headers are the cursor.",
        ],
        code: {
          label: "bash",
          code: `curl -N http://localhost:4000/v1/chat/completions \\
  -H "Authorization: Bearer sk-wiwi-…" \\
  -H "Content-Type: application/json" \\
  -H "x-wiwi-stream-id: 3f9a1c7e9b42d001" \\
  -H "Last-Event-ID: 41" \\
  -d @same-request.json`,
        },
      },
      {
        heading: "What happens on reconnect",
        paragraphs: [
          "The gateway checks the journal before routing. Frames after id 41 are replayed in order, then the live stream continues if the original upstream is still producing. If the journal is gone — TTL expired, a restart without the journal directory, or the byte cap was hit — the request simply starts fresh upstream: resume is an optimization, never a correctness requirement.",
          "The subtle part is the cursor. `Last-Event-ID` names a single frame, and the journal's ids are the client-visible ones, so \"resume after 41\" means exactly the frames the client has not applied yet. Event ids are on by default (`stream_event_ids`) for the same reason: a journal whose cursor the client cannot express is useless.",
        ],
        callout:
          "A stream journal is a retransmit buffer, not a chat history. It exists to make a dropped connection cheap; it is swept in minutes and never becomes a second source of truth.",
      },
    ],
    related: ["ai-gateway-101", "prompt-caching-deep-dive"],
  },
  {
    slug: "reasoning-translation",
    date: "2026-11-19",
    title: "Reasoning is not one knob: translating effort, budgets, and thinking modes",
    summary:
      "OpenAI takes an effort string, Anthropic a token budget or adaptive mode, Gemini a thinking budget. The gateway keeps the intent, not the spelling.",
    category: "Engineering",
    readMinutes: 6,
    intro:
      "Every provider models \"think harder\" differently: OpenAI takes an effort level, Anthropic takes a token budget or an adaptive mode, Gemini takes a thinking budget, and Claude Code sends yet another field. A gateway that forwards one knob and drops the rest silently changes how much the model thinks. wiwi's IR keeps four knobs and resolves them in a documented precedence order.",
    facts: [
      { label: "IR knobs", value: "reasoning_effort · thinking_budget · thinking_type · effort" },
      { label: "Effort ladder", value: "low 1024 · medium 8000 · high 32000 · xhigh 64000" },
      { label: "OpenAI-shaped", value: "Effort string passed natively" },
      { label: "Anthropic", value: "budget_tokens, adaptive, or output_config.effort" },
    ],
    sections: [
      {
        heading: "Four fields, one intent",
        paragraphs: [
          "`GenParams` carries `reasoning_effort` (the OpenAI-style level), `thinking_budget` (the token count), `thinking_type` (`enabled`, `adaptive`, `disabled`) and `effort` (Anthropic's own `output_config.effort`). They are not aliases: a caller can set several at once, and each provider understands a different subset. Two accessors, `effective_reasoning_effort()` and `effective_thinking_budget()`, collapse them into one answer per question.",
        ],
      },
      {
        heading: "The precedence ladder",
        bullets: [
          "An explicit `reasoning_effort` wins.",
          "`thinking_type: disabled` maps to `none` and outranks everything else — an off switch must not be re-enabled by a sibling knob.",
          "Anthropic's explicit `output_config.effort` is next.",
          "A token budget is mapped through the inverse ladder.",
          "`thinking_type: enabled` falls back to `medium`; `adaptive` stays unset because the model drives it.",
        ],
      },
      {
        paragraphs: [
          "The order is not academic. A mode outranking a budget once rewrote `{type: enabled, budget_tokens: 32000}` to `medium`, silently halving a caller's explicit budget on non-Anthropic backends. The reverse hole was worse: a mode-only request produced no reasoning control at all, so thinking was silently off for a caller who turned it on.",
        ],
      },
      {
        heading: "Mapping is lossy in both directions",
        paragraphs: [
          "An unknown effort returns `None` — thinking off — rather than an arbitrary budget, so a typo never silently turns reasoning on. The same rule covers malformed input: a non-numeric budget, a boolean, or NaN degrades to \"no resolvable budget\" instead of raising inside an adapter's `encode_request` and turning a client mistake into a 500.",
        ],
        code: {
          label: "python",
          code: `effort_to_thinking_budget("medium")  # 8000
thinking_budget_to_effort(8000)      # "medium"
thinking_budget_to_effort(0)         # "none"  (thinking disabled)`,
        },
      },
      {
        heading: "Why this is gateway work",
        paragraphs: [
          "A client should not have to know which backend it landed on. A Claude Code session may be served by GPT, so Anthropic's effort field has to survive the translation in the other direction; an OpenAI SDK caller asking for `reasoning_effort: high` against an Anthropic deployment has to become a real budget. The gateway is the only layer that sees both spellings at once.",
        ],
        callout:
          "The knob is the client's intent; the budget is the provider's dialect. The gateway's job is to keep the intent, not the spelling.",
      },
    ],
    related: ["multi-provider-routing", "ai-gateway-101"],
  },
  {
    slug: "one-gateway-many-clients",
    date: "2026-11-06",
    title: "Claude Code, Codex, and the OpenAI SDK on one gateway",
    summary:
      "Three clients, three wire dialects, one endpoint. Point each tool at wiwi and let the gateway re-encode responses into whatever the client expects.",
    category: "Guides",
    readMinutes: 5,
    intro:
      "This is the practical version of the hub-and-spoke pitch: Claude Code speaks Anthropic Messages, Codex speaks the OpenAI Responses API, and the OpenAI SDK speaks Chat Completions. wiwi decodes all three into one IR and re-encodes each response in the caller's own dialect, so one gateway serves all of them.",
    facts: [
      { label: "Claude Code", value: "POST /v1/messages" },
      { label: "Codex CLI", value: "POST /v1/responses" },
      { label: "OpenAI SDK", value: "POST /v1/chat/completions" },
      { label: "Auth", value: "Virtual keys, SHA-256 at rest" },
    ],
    sections: [
      {
        heading: "Each client keeps its own dialect",
        paragraphs: [
          "Nothing is forced into a lowest common denominator. Each inbound codec decodes its wire format into the shared IR, the router picks a deployment, and the same surface's encoder re-emits the result: streaming deltas included, tool calls included, errors included. A Claude Code client backed by GPT never sees an OpenAI frame.",
        ],
      },
      {
        heading: "Point the clients at it",
        paragraphs: [
          "Mint virtual keys in the console. Budgets, rate limits, and model access attach to the key rather than the tool, so the same Claude Code install can hold a cheap key for autocomplete and a larger one for long agent runs.",
        ],
        code: {
          label: "bash",
          code: `# Claude Code
export ANTHROPIC_BASE_URL=http://localhost:4000
export ANTHROPIC_API_KEY=sk-wiwi-…

# Codex CLI
export OPENAI_BASE_URL=http://localhost:4000/v1
export OPENAI_API_KEY=sk-wiwi-…

# OpenAI SDK
client = OpenAI(base_url="http://localhost:4000/v1", api_key="sk-wiwi-…")`,
        },
      },
      {
        heading: "Headers are part of the dialect",
        paragraphs: [
          "Anthropic Messages is header-and-body coupled: `anthropic-beta` gates features the body then relies on. Stripping the header while forwarding the body produces hard 400s and silently disables header-only capabilities, so wiwi forwards the inbound headers the client expects the upstream to see.",
        ],
      },
      {
        heading: "What the client never sees",
        paragraphs: [
          "Routing, key pools, cooldowns, retries, fallbacks, and pricing all happen behind the dialect boundary. When a deployment fails over mid-request, the response still arrives in the caller's format, from a client's point of view indistinguishable from a first try.",
        ],
        callout:
          "One endpoint is not one behavior: each client keeps its own wire format, streaming contract, and error shape. The gateway is the only thing that has to know all three.",
      },
    ],
    related: ["ai-gateway-101", "multi-provider-routing"],
  },
];

export function postBySlug(slug: string): BlogPost | undefined {
  return BLOG_POSTS.find((p) => p.slug === slug);
}

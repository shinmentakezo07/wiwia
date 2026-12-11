// Guides — step-by-step integration tutorials.
//
// Layout: an editorial index, not a card grid. Left column is a typographic
// list of tools (big names, brand logos, hairline rules, no boxes). Right
// column is a sticky "inspector" terminal that previews whichever tool you
// hover or focus: the exact diff, three steps, copy + open. On mobile the
// inspector is hidden and each row shows its config line inline.

import { useEffect, useMemo, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { ArrowRight, ArrowUpRight, Check, Copy, Search, X } from "lucide-react";

type Category = "Terminal" | "IDE" | "Desktop" | "Automation";
type Protocol = "OpenAI" | "Anthropic";

interface Guide {
  slug: string;
  title: string;
  description: string;
  category: Category;
  minutes: number;
  protocol: Protocol;
  line: string;
  logo: string;
}

const GW = "https://gw.local/v1";

const GUIDES: Guide[] = [
  { slug: "claude-code", title: "Claude Code", description: "Connect Claude Code to the gateway for AI-powered terminal assistance and coding with any model.", category: "Terminal", minutes: 3, protocol: "Anthropic", line: "ANTHROPIC_BASE_URL=https://gw.local", logo: "/logos/latest/claude-code.svg" },
  { slug: "codex-cli", title: "Codex CLI", description: "Use the gateway with OpenAI's Codex CLI for AI-powered terminal coding.", category: "Terminal", minutes: 3, protocol: "OpenAI", line: `base_url = "${GW}"`, logo: "/logos/latest/codex-cli.svg" },
  { slug: "opencode", title: "OpenCode", description: "Use the gateway with OpenCode CLI for AI-powered development workflows.", category: "Terminal", minutes: 3, protocol: "OpenAI", line: `"baseURL": "${GW}"`, logo: "/logos/latest/opencode.svg" },
  { slug: "gemini-cli", title: "Gemini CLI", description: "Run Google's open-source terminal agent through the gateway's OpenAI-compatible endpoint.", category: "Terminal", minutes: 3, protocol: "OpenAI", line: `OPENAI_BASE_URL=${GW}`, logo: "/logos/latest/gemini-cli.svg" },
  { slug: "aider", title: "Aider", description: "Pair-program in your terminal with any model behind the gateway.", category: "Terminal", minutes: 2, protocol: "OpenAI", line: `--openai-api-base ${GW}`, logo: "/logos/latest/aider.svg" },
  { slug: "cursor", title: "Cursor", description: "Use the gateway with Cursor in plan and agent mode. Tab autocomplete and inline edit stay on Cursor's backend.", category: "IDE", minutes: 4, protocol: "OpenAI", line: `Override OpenAI Base URL → ${GW}`, logo: "/logos/latest/cursor.svg" },
  { slug: "cline", title: "Cline", description: "Integrate the gateway with Cline for AI-powered coding assistance directly in VS Code.", category: "IDE", minutes: 3, protocol: "OpenAI", line: `"openAiBaseUrl": "${GW}"`, logo: "/logos/latest/cline.svg" },
  { slug: "continue", title: "Continue", description: "Use the gateway with Continue's open-source assistant for VS Code, JetBrains and the CLI.", category: "IDE", minutes: 3, protocol: "OpenAI", line: `apiBase: ${GW}`, logo: "/logos/latest/continue.png" },
  { slug: "roo-code", title: "Roo Code", description: "Route every Roo Code mode in VS Code through the gateway.", category: "IDE", minutes: 3, protocol: "OpenAI", line: `Base URL → ${GW}`, logo: "/logos/latest/roo-code.svg" },
  { slug: "kilo-code", title: "Kilo Code", description: "Use the gateway as Kilo Code's OpenAI-compatible provider.", category: "IDE", minutes: 3, protocol: "OpenAI", line: `Base URL → ${GW}`, logo: "/logos/latest/kilo-code.svg" },
  { slug: "zed", title: "Zed", description: "Register the gateway as an OpenAI-compatible provider for Zed's Agent Panel.", category: "IDE", minutes: 4, protocol: "OpenAI", line: `"api_url": "${GW}"`, logo: "/logos/latest/zed.svg" },
  { slug: "github-copilot", title: "GitHub Copilot", description: "Use the gateway as a model provider in GitHub's Copilot desktop app for agent sessions with any model.", category: "Desktop", minutes: 4, protocol: "OpenAI", line: `Provider endpoint → ${GW}`, logo: "/logos/latest/github-copilot.svg" },
  { slug: "open-webui", title: "Open WebUI", description: "Add the gateway as an OpenAI connection in a self-hosted chat UI.", category: "Desktop", minutes: 3, protocol: "OpenAI", line: `OPENAI_API_BASE_URL=${GW}`, logo: "/logos/latest/open-webui.svg" },
  { slug: "librechat", title: "LibreChat", description: "Define the gateway as a custom endpoint in librechat.yaml.", category: "Desktop", minutes: 4, protocol: "OpenAI", line: `baseURL: "${GW}"`, logo: "/logos/latest/librechat.svg" },
  { slug: "n8n", title: "n8n", description: "Connect n8n workflow automation to the gateway for AI-powered automation pipelines.", category: "Automation", minutes: 5, protocol: "OpenAI", line: `Base URL: ${GW}`, logo: "/logos/latest/n8n.svg" },
  { slug: "langchain", title: "LangChain", description: "Point ChatOpenAI at the gateway with a one-line base_url change.", category: "Automation", minutes: 2, protocol: "OpenAI", line: `ChatOpenAI(base_url="${GW}")`, logo: "/logos/latest/langchain.svg" },
  { slug: "vercel-ai-sdk", title: "Vercel AI SDK", description: "Create an OpenAI-compatible provider for generateText and streamText.", category: "Automation", minutes: 3, protocol: "OpenAI", line: `createOpenAICompatible({ baseURL: "${GW}" })`, logo: "/logos/latest/vercel-ai-sdk.svg" },
];

const CATEGORIES: Category[] = ["Terminal", "IDE", "Desktop", "Automation"];
const LABEL: Record<Category, string> = { Terminal: "CLI agents", IDE: "Editors", Desktop: "Chat apps", Automation: "Frameworks" };
const ORIGINAL: Record<Protocol, string> = { OpenAI: "https://api.openai.com/v1", Anthropic: "https://api.anthropic.com" };

function LogoMark({ guide, className = "size-8" }: { guide: Guide; className?: string }) {
  return (
    <span className={`flex shrink-0 items-center justify-center rounded-md bg-white/95 p-1 ${className}`} aria-hidden>
      <img src={guide.logo} alt="" loading="lazy" className="size-full object-contain" />
    </span>
  );
}

function CopyButton({ text, label = "Copy" }: { text: string; label?: string }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const t = window.setTimeout(() => setCopied(false), 1400);
    return () => window.clearTimeout(t);
  }, [copied]);
  return (
    <button
      type="button"
      onClick={() => void navigator.clipboard?.writeText(text).then(() => setCopied(true))}
      className="inline-flex h-9 items-center gap-1.5 rounded-full border border-white/15 px-3.5 text-[12.5px] font-medium text-[var(--admin-text)] transition-colors hover:border-white/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/40"
    >
      {copied ? <Check size={13} className="text-emerald-300" /> : <Copy size={13} />}
      {copied ? "Copied" : label}
    </button>
  );
}

/* ── inspector (sticky preview) ───────────────────────────────────────── */

function Inspector({ guide }: { guide: Guide }) {
  return (
    <div className="overflow-hidden rounded-xl bg-[#050607] ring-1 ring-white/[0.08]">
      <div className="flex items-center gap-2 border-b border-white/[0.06] px-4 py-2.5">
        <span className="size-2.5 rounded-full bg-white/10" />
        <span className="size-2.5 rounded-full bg-white/10" />
        <span className="size-2.5 rounded-full bg-white/10" />
        <span className="ml-2 font-mono text-[11px] text-[var(--admin-text-dim)]">~/{guide.slug}</span>
      </div>

      <div key={guide.slug} className="guides-diff-in p-6">
        <div className="flex items-center gap-3">
          <LogoMark guide={guide} className="size-11" />
          <div>
            <p className="text-[19px] font-semibold tracking-[-0.02em] text-[var(--admin-text)]">{guide.title}</p>
            <p className="font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
              {guide.protocol} API · {guide.minutes} min
            </p>
          </div>
        </div>
        <p className="mt-4 text-[13.5px] leading-relaxed text-[var(--admin-text-muted)]">{guide.description}</p>

        <pre className="mt-5 overflow-x-auto rounded-lg bg-white/[0.03] py-3 font-mono text-[12px] leading-6">
          <div className="px-4 text-rose-300/70"><span className="mr-3 select-none">−</span><span className="line-through decoration-rose-400/40">{ORIGINAL[guide.protocol]}</span></div>
          <div className="bg-emerald-500/[0.07] px-4 text-emerald-200"><span className="mr-3 select-none text-emerald-400">+</span>{guide.line}</div>
        </pre>

        <ol className="mt-5 space-y-2 text-[13px] text-[var(--admin-text-muted)]">
          {["Create a virtual key in the console", "Swap the base URL (above)", "Pick any model — failover and logs are on"].map((s, n) => (
            <li key={s} className="flex gap-3">
              <span className="font-mono text-[11px] leading-5 text-[var(--admin-text-dim)]">0{n + 1}</span>
              {s}
            </li>
          ))}
        </ol>

        <div className="mt-6 flex flex-wrap gap-2">
          <Link
            to={`/guides/${guide.slug}`}
            className="group inline-flex h-9 items-center gap-1.5 rounded-full bg-white px-4 text-[12.5px] font-semibold text-black transition-transform active:scale-[0.98] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/50"
          >
            Open guide <ArrowRight size={13} className="transition-transform group-hover:translate-x-0.5" />
          </Link>
          <CopyButton text={guide.line} label="Copy line" />
        </div>
      </div>
    </div>
  );
}

/* ── page ──────────────────────────────────────────────────────────────── */

export function GuidesPage() {
  const [query, setQuery] = useState("");
  const [active, setActive] = useState<Category | null>(null);
  const [selSlug, setSelSlug] = useState(GUIDES[0].slug);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      const t = e.target as HTMLElement | null;
      const typing = t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.isContentEditable);
      if (e.key === "/" && !typing) {
        e.preventDefault();
        inputRef.current?.focus();
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const q = query.trim().toLowerCase();
  const filtered = useMemo(
    () =>
      GUIDES.filter(
        (g) =>
          (!active || g.category === active) &&
          (!q || g.title.toLowerCase().includes(q) || g.description.toLowerCase().includes(q) || g.line.toLowerCase().includes(q)),
      ),
    [q, active],
  );
  const grouped = CATEGORIES.map((c) => ({ c, items: filtered.filter((g) => g.category === c) })).filter((x) => x.items.length);
  const sel = filtered.find((g) => g.slug === selSlug) ?? filtered[0];
  const fastest = Math.min(...GUIDES.map((g) => g.minutes));
  let n = 0;

  return (
    <div className="mx-auto max-w-6xl px-1 pb-24">
      {/* ── hero: big type + logo fan ── */}
      <header className="grid gap-10 border-b border-white/[0.07] pb-12 pt-8 lg:grid-cols-[1fr_auto] lg:items-end">
        <div>
          <p className="font-mono text-[11px] uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">Guides / {GUIDES.length} tools</p>
          <h1 className="mt-5 max-w-3xl text-[clamp(2.6rem,7vw,5.5rem)] font-bold leading-[0.95] tracking-[-0.055em] text-[var(--admin-text)]">
            One line.<br />
            <span className="bg-gradient-to-r from-white/70 to-white/20 bg-clip-text text-transparent">Every tool you already use.</span>
          </h1>
        </div>
        <div className="lg:text-right">
          <div className="flex -space-x-2 lg:justify-end" aria-hidden>
            {GUIDES.slice(0, 8).map((g) => (
              <span key={g.slug} className="rounded-lg ring-4 ring-[var(--admin-bg,#000)] transition-transform motion-safe:hover:-translate-y-1">
                <LogoMark guide={g} className="size-10" />
              </span>
            ))}
            <span className="flex size-10 items-center justify-center rounded-lg bg-white/10 font-mono text-[11px] text-[var(--admin-text-muted)] ring-4 ring-[var(--admin-bg,#000)]">+{GUIDES.length - 8}</span>
          </div>
          <p className="mt-4 max-w-xs text-[14px] leading-relaxed text-[var(--admin-text-muted)] lg:ml-auto">
            Swap the base URL, add a virtual key, keep your workflow. Fastest setup: {fastest} minutes.
          </p>
        </div>
      </header>

      {/* ── controls: underline search + text tabs ── */}
      <div className="sticky top-[64px] z-30 -mx-1 flex flex-col gap-3 border-b border-white/[0.07] bg-[#000000d9] px-1 py-3 backdrop-blur-xl sm:flex-row sm:items-center sm:justify-between">
        <nav aria-label="Filter by category" className="flex gap-5 overflow-x-auto text-[13px]">
          {([null, ...CATEGORIES] as (Category | null)[]).map((c) => {
            const on = active === c;
            return (
              <button
                key={c ?? "all"}
                type="button"
                aria-pressed={on}
                onClick={() => setActive(c)}
                className={`relative shrink-0 py-1 transition-colors focus-visible:outline-none focus-visible:text-white ${on ? "text-[var(--admin-text)]" : "text-[var(--admin-text-dim)] hover:text-[var(--admin-text-muted)]"}`}
              >
                {c ?? "All"}
                <sup className="ml-0.5 font-mono text-[9.5px] text-[var(--admin-text-dim)]">{c ? GUIDES.filter((g) => g.category === c).length : GUIDES.length}</sup>
                {on && <span className="absolute inset-x-0 -bottom-[13px] h-px bg-white" aria-hidden />}
              </button>
            );
          })}
        </nav>
        <label className="relative flex items-center border-b border-white/15 focus-within:border-white sm:w-72">
          <Search size={14} className="pointer-events-none text-[var(--admin-text-dim)]" aria-hidden />
          <input
            ref={inputRef}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                setQuery("");
                e.currentTarget.blur();
              }
            }}
            placeholder="Search tools or env vars"
            aria-label="Search guides"
            className="h-9 w-full bg-transparent pl-2.5 pr-8 text-[13px] text-[var(--admin-text)] placeholder:text-[var(--admin-text-dim)] focus:outline-none"
          />
          {query ? (
            <button type="button" onClick={() => setQuery("")} aria-label="Clear search" className="absolute right-0 p-1 text-[var(--admin-text-dim)] hover:text-white">
              <X size={14} />
            </button>
          ) : (
            <kbd className="absolute right-0 hidden font-mono text-[11px] text-[var(--admin-text-dim)] sm:block" aria-hidden>/</kbd>
          )}
        </label>
      </div>

      {/* ── index + inspector ── */}
      {sel ? (
        <div className="grid gap-10 pt-6 lg:grid-cols-[minmax(0,1fr)_400px]">
          <div aria-live="polite">
            {grouped.map(({ c, items }) => (
              <section key={c} aria-labelledby={`cat-${c}`} className="mb-8">
                <h2 id={`cat-${c}`} className="flex items-baseline gap-3 pb-2 font-mono text-[11px] uppercase tracking-[0.18em] text-[var(--admin-text-dim)]">
                  {c}
                  <span className="normal-case tracking-normal">— {LABEL[c]}</span>
                </h2>
                <ul>
                  {items.map((g) => {
                    n += 1;
                    const on = g.slug === sel.slug;
                    return (
                      <li key={g.slug} className="border-t border-white/[0.06]">
                        <Link
                          to={`/guides/${g.slug}`}
                          onMouseEnter={() => setSelSlug(g.slug)}
                          onFocus={() => setSelSlug(g.slug)}
                          className="group grid grid-cols-[2rem_auto_1fr_auto] items-center gap-4 py-4 focus-visible:outline-none"
                        >
                          <span className={`font-mono text-[11px] tabular-nums transition-colors ${on ? "text-white" : "text-[var(--admin-text-dim)]"}`}>{String(n).padStart(2, "0")}</span>
                          <span className={`transition-[filter,opacity] ${on ? "" : "opacity-70 grayscale group-hover:opacity-100 group-hover:grayscale-0"}`}>
                            <LogoMark guide={g} />
                          </span>
                          <span className="min-w-0">
                            <span className={`block truncate text-[clamp(1.15rem,2.2vw,1.55rem)] font-semibold tracking-[-0.03em] transition-[color,transform] duration-200 ${on ? "text-white motion-safe:translate-x-1" : "text-[var(--admin-text-muted)]"}`}>
                              {g.title}
                            </span>
                            <code className="mt-1 block truncate font-mono text-[11px] text-emerald-200/70 lg:hidden">+ {g.line}</code>
                          </span>
                          <span className="flex items-center gap-3 font-mono text-[11px] text-[var(--admin-text-dim)]">
                            <span className="hidden sm:inline">{g.minutes} min</span>
                            <ArrowUpRight size={16} className={`transition-[color,transform] ${on ? "text-white motion-safe:-translate-y-0.5 motion-safe:translate-x-0.5" : ""}`} />
                          </span>
                        </Link>
                      </li>
                    );
                  })}
                </ul>
              </section>
            ))}
          </div>

          <aside aria-label="Guide preview" className="hidden lg:block">
            <div className="sticky top-[140px]">
              <Inspector guide={sel} />
            </div>
          </aside>
        </div>
      ) : (
        <div className="py-20 text-center">
          <p className="text-[clamp(1.5rem,3vw,2.25rem)] font-semibold tracking-[-0.03em] text-[var(--admin-text)]">Nothing for “{query.trim() || active}”.</p>
          <p className="mx-auto mt-3 max-w-sm text-[13.5px] text-[var(--admin-text-muted)]">If it speaks the OpenAI or Anthropic API, the same one-line change works.</p>
          <button type="button" onClick={() => { setQuery(""); setActive(null); }} className="mt-6 text-[13px] text-white underline underline-offset-4">
            Clear filters
          </button>
        </div>
      )}

      {/* ── closing: full-bleed type, no box ── */}
      <section aria-labelledby="guides-cta" className="mt-16 border-t border-white/[0.07] pt-14">
        <p className="font-mono text-[11px] uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">Missing a tool?</p>
        <h2 id="guides-cta" className="mt-4 max-w-3xl text-[clamp(1.8rem,4vw,3rem)] font-bold leading-[1.05] tracking-[-0.045em] text-[var(--admin-text)]">
          The universal guide is <span className="font-mono text-emerald-300">OPENAI_BASE_URL</span>.
        </h2>
        <div className="mt-8 flex flex-wrap items-center gap-3">
          <Link to="/docs" className="group inline-flex h-11 items-center gap-2 rounded-full bg-white px-6 text-[14px] font-semibold text-black active:scale-[0.98]">
            Read the docs <ArrowRight size={15} className="transition-transform group-hover:translate-x-0.5" />
          </Link>
          <CopyButton text={`OPENAI_BASE_URL=${GW}`} label="Copy env var" />
          <Link to="/contact" className="ml-1 text-[14px] text-[var(--admin-text-muted)] underline-offset-4 hover:text-white hover:underline">
            Request a guide
          </Link>
        </div>
      </section>
    </div>
  );
}

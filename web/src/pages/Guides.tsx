// Guides — step-by-step integration tutorials.
//
// Layout: a setup manual with a live terminal. The hero states the whole
// story as one diff — minus the vendor URL, plus your gateway. A sticky
// control bar (category chips + search) filters an editorial ledger of
// tools grouped into chapters with oversized numerals. On desktop a sticky
// inspector terminal previews the hovered/focused row: the exact swap, the
// three universal steps, copy + open. On touch the inspector is hidden and
// every row carries its config line inline.

import { useEffect, useMemo, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { ArrowRight, ArrowUpRight, Search, X } from "lucide-react";
import {
  CATEGORY_LABEL,
  GW,
  GUIDES,
  GUIDE_CATEGORIES,
  ORIGINAL_URL,
  type Guide,
  type GuideCategory,
} from "@/data/guides";
import { CopyButton, GuideLogo, SwapDiff } from "@/components/guides-shared";

/* ── inspector (sticky preview terminal) ───────────────────────────────── */

function Inspector({ guide }: { guide: Guide }) {
  return (
    <div className="overflow-hidden rounded-xl bg-[#050607] ring-1 ring-white/[0.08]">
      <div className="flex items-center gap-2 border-b border-white/[0.06] px-4 py-2.5">
        <span className="size-2.5 rounded-full bg-white/10" aria-hidden />
        <span className="size-2.5 rounded-full bg-white/10" aria-hidden />
        <span className="size-2.5 rounded-full bg-white/10" aria-hidden />
        <span className="ml-1.5 font-mono text-[11px] text-[var(--admin-text-dim)]">~/setup/{guide.slug}</span>
        <span className="ml-auto rounded-full border border-white/10 px-2 py-0.5 font-mono text-[10px] uppercase tracking-[0.1em] text-[var(--admin-text-dim)]">
          {guide.protocol}
        </span>
      </div>

      <div key={guide.slug} className="guides-diff-in p-6">
        <div className="flex items-center gap-3">
          <GuideLogo guide={guide} className="size-11" />
          <div className="min-w-0">
            <p className="text-[19px] font-semibold tracking-[-0.02em] text-[var(--admin-text)]">{guide.title}</p>
            <p className="font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
              {guide.minutes} min setup
            </p>
          </div>
        </div>
        <p className="mt-4 text-[13.5px] leading-relaxed text-[var(--admin-text-muted)]">{guide.description}</p>

        <div className="mt-5 overflow-hidden rounded-lg bg-white/[0.03]">
          <SwapDiff bare before={ORIGINAL_URL[guide.protocol]} after={guide.line} />
        </div>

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
            className="group inline-flex h-11 items-center gap-1.5 rounded-full bg-white px-5 text-[13px] font-semibold text-black transition-transform active:scale-[0.98] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/50"
          >
            Open guide <ArrowRight size={13} className="transition-transform group-hover:translate-x-0.5" aria-hidden />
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
  const [active, setActive] = useState<GuideCategory | null>(null);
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
  const grouped = GUIDE_CATEGORIES.map((c) => ({ c, items: filtered.filter((g) => g.category === c) })).filter(
    (x) => x.items.length,
  );
  const sel = filtered.find((g) => g.slug === selSlug) ?? filtered[0];
  const fastest = Math.min(...GUIDES.map((g) => g.minutes));
  let n = 0;

  return (
    <div className="mx-auto max-w-6xl px-1 pb-24">
      {/* ── hero: the whole story as one diff ── */}
      <header className="border-b border-white/[0.07] pb-12 pt-8">
        <p className="font-mono text-[11px] uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">
          Setup guides — {GUIDES.length} tools · {GUIDE_CATEGORIES.length} categories
        </p>
        <h1 className="mt-6 max-w-4xl text-[clamp(2.9rem,8vw,6rem)] font-bold leading-[0.92] tracking-[-0.055em] text-[var(--admin-text)]">
          One URL.
          <br />
          <span className="bg-gradient-to-r from-white/70 to-white/20 bg-clip-text text-transparent">Every tool.</span>
        </h1>
        <p className="mt-6 max-w-2xl text-[15px] leading-relaxed text-[var(--admin-text-muted)]">
          Swap the base URL, mint a virtual key, and the tools you already use — Claude Code, Cursor, Cline, LangChain —
          speak to every model behind the gateway. Fastest setup: {fastest} minutes.
        </p>
        <div className="mt-8 max-w-2xl">
          <SwapDiff
            before={ORIGINAL_URL[GUIDES[0].protocol]}
            after={GUIDES[0].line}
            label="the whole integration"
            caret
          />
        </div>
      </header>

      {/* ── controls: category chips + search ── */}
      <div className="sticky top-[64px] z-30 -mx-1 border-b border-white/[0.07] bg-[#000000d9] px-1 backdrop-blur-xl">
        <div className="flex flex-col gap-3 py-3 sm:flex-row sm:items-center sm:justify-between">
          <nav aria-label="Filter by category" className="-mx-1 flex gap-2 overflow-x-auto px-1 py-0.5">
            {([null, ...GUIDE_CATEGORIES] as (GuideCategory | null)[]).map((c) => {
              const on = active === c;
              const count = c ? GUIDES.filter((g) => g.category === c).length : GUIDES.length;
              return (
                <button
                  key={c ?? "all"}
                  type="button"
                  aria-pressed={on}
                  onClick={() => setActive(c)}
                  className={`inline-flex min-h-11 shrink-0 items-center gap-1.5 rounded-full border px-4 text-[13px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/40 ${
                    on
                      ? "border-white bg-white text-black"
                      : "border-white/[0.12] text-[var(--admin-text-muted)] hover:border-white/30 hover:text-[var(--admin-text)]"
                  }`}
                >
                  {c ?? "All"}
                  <sup className="font-mono text-[9.5px] font-normal opacity-70">{count}</sup>
                </button>
              );
            })}
          </nav>
          <label className="relative flex h-11 min-w-0 items-center gap-2 rounded-full border border-white/[0.12] bg-white/[0.02] pl-4 pr-3 focus-within:border-white/40 sm:w-80">
            <Search size={14} className="pointer-events-none shrink-0 text-[var(--admin-text-dim)]" aria-hidden />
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
              className="h-full min-w-0 w-full bg-transparent text-[13px] text-[var(--admin-text)] placeholder:text-[var(--admin-text-dim)] focus:outline-none"
            />
            {query ? (
              <button
                type="button"
                onClick={() => setQuery("")}
                aria-label="Clear search"
                className="flex h-11 w-11 shrink-0 items-center justify-center rounded-full text-[var(--admin-text-dim)] hover:text-white"
              >
                <X size={14} aria-hidden />
              </button>
            ) : (
              <kbd className="hidden shrink-0 font-mono text-[11px] text-[var(--admin-text-dim)] sm:block" aria-hidden>
                /
              </kbd>
            )}
          </label>
        </div>
      </div>

      {/* ── ledger + inspector ── */}
      {sel ? (
        <div className="grid gap-10 pt-10 lg:grid-cols-[minmax(0,1fr)_400px]">
          <div aria-live="polite" className="min-w-0">
            {grouped.map(({ c, items }, ci) => (
              <section key={c} aria-labelledby={`cat-${c}`} className={ci ? "mt-12" : ""}>
                <div className="flex items-end justify-between gap-4 pb-3">
                  <h2 id={`cat-${c}`} className="m-0 flex items-baseline gap-3">
                    <span
                      className="font-mono text-[clamp(1.6rem,3vw,2.2rem)] leading-none text-white/[0.14]"
                      aria-hidden
                    >
                      {String(ci + 1).padStart(2, "0")}
                    </span>
                    <span className="text-[clamp(1.3rem,2.6vw,1.7rem)] font-semibold tracking-[-0.03em] text-[var(--admin-text)]">
                      {c}
                    </span>
                    <span className="hidden font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)] sm:inline">
                      — {CATEGORY_LABEL[c]}
                    </span>
                  </h2>
                  <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">{items.length}</span>
                </div>
                <ul className="m-0 list-none p-0">
                  {items.map((g) => {
                    n += 1;
                    const on = g.slug === sel.slug;
                    return (
                      <li key={g.slug} className="border-t border-white/[0.08]">
                        <Link
                          to={`/guides/${g.slug}`}
                          onMouseEnter={() => setSelSlug(g.slug)}
                          onFocus={() => setSelSlug(g.slug)}
                          className="group grid min-h-[68px] grid-cols-[2rem_auto_1fr_auto] items-center gap-4 rounded-lg py-2 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
                        >
                          <span
                            className={`font-mono text-[11px] tabular-nums transition-colors ${
                              on ? "text-white" : "text-[var(--admin-text-dim)]"
                            }`}
                          >
                            {String(n).padStart(2, "0")}
                          </span>
                          <span
                            className={`transition-[filter,opacity] ${
                              on ? "" : "opacity-70 grayscale group-hover:opacity-100 group-hover:grayscale-0"
                            }`}
                          >
                            <GuideLogo guide={g} />
                          </span>
                          <span className="min-w-0">
                            <span
                              className={`block truncate text-[clamp(1.2rem,2.4vw,1.6rem)] font-semibold tracking-[-0.03em] transition-[color,transform] duration-200 ${
                                on ? "text-white motion-safe:translate-x-1" : "text-[var(--admin-text-muted)]"
                              }`}
                            >
                              {g.title}
                            </span>
                            <code className="mt-1 block truncate font-mono text-[11px] text-emerald-200/70 lg:hidden">
                              + {g.line}
                            </code>
                          </span>
                          <span className="flex items-center gap-3 font-mono text-[11px] text-[var(--admin-text-dim)]">
                            <span className="hidden uppercase tracking-[0.1em] md:inline">{g.protocol}</span>
                            <span className="hidden sm:inline">{g.minutes} min</span>
                            <ArrowUpRight
                              size={16}
                              className={`transition-[color,transform] ${
                                on ? "text-white motion-safe:-translate-y-0.5 motion-safe:translate-x-0.5" : ""
                              }`}
                              aria-hidden
                            />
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
        <div className="py-24 text-center">
          <p className="text-[clamp(1.5rem,3vw,2.25rem)] font-semibold tracking-[-0.03em] text-[var(--admin-text)]">
            Nothing for “{query.trim() || active}”.
          </p>
          <p className="mx-auto mt-3 max-w-sm text-[13.5px] text-[var(--admin-text-muted)]">
            If it speaks the OpenAI or Anthropic API, the same one-line change works.
          </p>
          <button
            type="button"
            onClick={() => {
              setQuery("");
              setActive(null);
            }}
            className="mt-6 inline-flex min-h-11 items-center rounded-full border border-white/15 px-5 text-[13px] font-medium text-[var(--admin-text)] transition-colors hover:border-white/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/40"
          >
            Clear filters
          </button>
        </div>
      )}

      {/* ── closing: the universal fallback ── */}
      <section aria-labelledby="guides-cta" className="mt-20 border-t border-white/[0.07] pt-14">
        <p className="font-mono text-[11px] uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">Missing a tool?</p>
        <h2
          id="guides-cta"
          className="mt-4 max-w-3xl text-[clamp(1.8rem,4vw,3rem)] font-bold leading-[1.05] tracking-[-0.045em] text-[var(--admin-text)]"
        >
          The universal guide is <span className="font-mono text-emerald-300">OPENAI_BASE_URL</span>.
        </h2>
        <div className="mt-8 flex flex-wrap items-center gap-3">
          <Link
            to="/docs"
            className="group inline-flex h-11 items-center gap-2 rounded-full bg-white px-6 text-[14px] font-semibold text-black transition-transform active:scale-[0.98] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/50"
          >
            Read the docs <ArrowRight size={15} className="transition-transform group-hover:translate-x-0.5" aria-hidden />
          </Link>
          <CopyButton text={`OPENAI_BASE_URL=${GW}`} label="Copy env var" />
          <Link
            to="/contact"
            className="ml-1 text-[14px] text-[var(--admin-text-muted)] underline-offset-4 hover:text-white hover:underline"
          >
            Request a guide
          </Link>
        </div>
      </section>
    </div>
  );
}

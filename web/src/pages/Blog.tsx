// Blog — listing page backed by the shared blog data module. Each entry links
// to its full article at /blog/:slug.
//
// Visual language: flat ledger, same as the rest of the public front — mono
// micro-labels, hairline rules, a sticky post index on desktop, and a timeline
// spine running down the entries. The newest post leads as an editorial
// feature block; the rest are numbered, date-keyed rows. A category filter
// doubles as navigation on mobile, where the sidebar index is hidden.
// No boxed cards, no beams, no glow.

import { useMemo, useState } from "react";
import type { CSSProperties } from "react";
import { Link } from "react-router-dom";
import { ArrowRight, ArrowUpRight, Clock } from "lucide-react";
import { BLOG_POSTS } from "@/data/blog";

function formatDate(iso: string): string {
  return new Date(iso).toLocaleDateString("en-US", {
    year: "numeric",
    month: "long",
    day: "numeric",
  });
}

function pad(n: number): string {
  return String(n).padStart(2, "0");
}

// Class strings are literal so Tailwind's scanner keeps them.
const CATEGORY_META: Record<string, { dot: string; text: string }> = {
  Guides: { dot: "bg-sky-400", text: "text-sky-300/80" },
  Engineering: { dot: "bg-violet-400", text: "text-violet-300/80" },
  Architecture: { dot: "bg-amber-400", text: "text-amber-300/80" },
  "Self-hosting": { dot: "bg-emerald-400", text: "text-emerald-300/80" },
  Comparisons: { dot: "bg-blue-400", text: "text-blue-300/80" },
};
const CATEGORY_FALLBACK = { dot: "bg-white/25", text: "text-[var(--admin-text-dim)]" };

const FOCUS_RING =
  "outline-none focus-visible:ring-2 focus-visible:ring-blue-500/60";

export function BlogPage() {
  const sorted = useMemo(
    () =>
      [...BLOG_POSTS].sort(
        (a, b) => new Date(b.date).getTime() - new Date(a.date).getTime(),
      ),
    [],
  );
  const [category, setCategory] = useState("All");

  // Derived from the posts themselves, so a new category never needs a second
  // edit. Insertion order follows the date-sorted list, keeping chips stable
  // as posts are added.
  const categories = useMemo(() => {
    const counts = new Map<string, number>();
    for (const p of sorted) counts.set(p.category, (counts.get(p.category) ?? 0) + 1);
    return [
      { name: "All", count: sorted.length },
      ...Array.from(counts, ([name, count]) => ({ name, count })),
    ];
  }, [sorted]);

  const visible =
    category === "All" ? sorted : sorted.filter((p) => p.category === category);
  const showFeatured = category === "All";
  const [featured, ...rest] = visible;
  const rows = showFeatured ? rest : visible;
  const totalMinutes = BLOG_POSTS.reduce((n, p) => n + p.readMinutes, 0);
  const featuredMeta = CATEGORY_META[featured.category] ?? CATEGORY_FALLBACK;

  return (
    <div className="mx-auto max-w-5xl pb-16">
      {/* Header — quiet typographic open, no boxed hero */}
      <header className="scroll-reveal pb-6 pt-4 sm:pt-8">
        <p className="font-mono text-[10.5px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
          <span className="text-blue-400/80">writing</span>
          <span aria-hidden> · </span>
          engineering
        </p>
        <h1 className="mt-3 max-w-xl text-[clamp(2.1rem,5vw,3.35rem)] font-semibold leading-[1.06] tracking-[-0.04em] text-[var(--admin-text)]">
          Blog
        </h1>
        <p className="mt-5 max-w-[52ch] text-[14.5px] leading-[1.75] text-[var(--admin-text-muted)] sm:text-[15px]">
          News, tutorials, and deep-dives on AI gateways, model routing, LLM
          costs, and shipping production AI apps — grounded in what the gateway
          actually does.
        </p>
        <div className="mt-6 flex flex-wrap items-baseline justify-between gap-x-6 gap-y-2 border-t border-[var(--admin-border)] pt-4">
          <p className="flex flex-wrap items-center gap-x-3 gap-y-1.5 font-mono text-[11px] tracking-[0.04em] text-[var(--admin-text-dim)]">
            <span>
              <span className="text-[var(--admin-text)]">{BLOG_POSTS.length}</span> posts
            </span>
            <span aria-hidden>·</span>
            <span>
              <span className="text-[var(--admin-text)]">{totalMinutes}</span> min total
            </span>
            <span aria-hidden>·</span>
            <span>
              latest{" "}
              <a
                href={`#${featured.slug}`}
                className={`text-blue-300 transition-colors hover:text-blue-200 ${FOCUS_RING}`}
              >
                {featured.title}
              </a>
            </span>
          </p>
          <p className="font-mono text-[10px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
            index · {pad(BLOG_POSTS.length)}
          </p>
        </div>
      </header>

      {/* Category filter — real navigation on mobile, where the sidebar is hidden */}
      <div
        role="group"
        aria-label="Filter posts by category"
        className="flex flex-wrap items-center gap-x-1 gap-y-1 border-y border-[var(--admin-border)] py-1.5"
      >
        {categories.map((c) => {
          const active = category === c.name;
          const meta = CATEGORY_META[c.name] ?? CATEGORY_FALLBACK;
          return (
            <button
              key={c.name}
              type="button"
              aria-pressed={active}
              onClick={() => setCategory(c.name)}
              className={`inline-flex min-h-11 items-center gap-2 rounded-md px-3 font-mono text-[11px] uppercase tracking-[0.12em] transition-colors ${FOCUS_RING} ${
                active
                  ? "bg-white/[0.05] text-[var(--admin-text)]"
                  : "text-[var(--admin-text-dim)] hover:bg-white/[0.02] hover:text-[var(--admin-text-muted)]"
              }`}
            >
              <span
                aria-hidden
                className={`size-1.5 shrink-0 rounded-full ${active ? meta.dot : "bg-white/20"}`}
              />
              {c.name}
              <span className="font-mono text-[10px] tabular-nums opacity-60">
                {pad(c.count)}
              </span>
            </button>
          );
        })}
      </div>

      <div className="mt-8 lg:grid lg:grid-cols-[176px_minmax(0,1fr)] lg:gap-10">
        {/* Post index — sticky sidebar on desktop, hidden on mobile */}
        <aside className="mb-6 lg:mb-0">
          <nav
            aria-label="Jump to post"
            className="hidden flex-col gap-0.5 lg:sticky lg:top-6 lg:flex"
          >
            <p className="mb-2 flex items-baseline justify-between font-mono text-[10px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
              <span>Index</span>
              <span className="tabular-nums">{pad(visible.length)}</span>
            </p>
            {visible.map((p, i) => {
              const meta = CATEGORY_META[p.category] ?? CATEGORY_FALLBACK;
              return (
                <a
                  key={p.slug}
                  href={`#${p.slug}`}
                  className={`group inline-flex min-h-11 items-center gap-2 rounded-md px-3 font-mono text-[12px] text-[var(--admin-text-muted)] transition-colors hover:bg-white/[0.02] hover:text-[var(--admin-text)] ${FOCUS_RING}`}
                >
                  <span
                    aria-hidden
                    className={`size-1.5 shrink-0 rounded-full ${meta.dot}`}
                  />
                  <span className="truncate">{p.slug}</span>
                  <span className="ml-auto text-[10px] tabular-nums text-[var(--admin-text-dim)] transition-colors group-hover:text-[var(--admin-text-muted)]">
                    {pad(i + 1)}
                  </span>
                </a>
              );
            })}
            {category !== "All" && (
              <button
                type="button"
                onClick={() => setCategory("All")}
                className={`mt-2 inline-flex min-h-11 items-center rounded-md px-3 font-mono text-[11px] uppercase tracking-[0.12em] text-blue-300 transition-colors hover:bg-white/[0.02] hover:text-blue-200 ${FOCUS_RING}`}
              >
                Clear filter
              </button>
            )}
          </nav>
        </aside>

        {/* Article ledger */}
        <section aria-label="All posts">
          <div className="mb-5 flex items-baseline justify-between gap-4 border-b border-[var(--admin-border)] pb-3">
            <h2 className="font-mono text-[10px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
              {category === "All" ? "Latest writing" : category}
            </h2>
            <span
              aria-live="polite"
              className="font-mono text-[10px] tabular-nums text-[var(--admin-text-dim)]"
            >
              {pad(visible.length)} {visible.length === 1 ? "post" : "posts"}
            </span>
          </div>

          {visible.length === 0 ? (
            <div className="rounded-lg border border-dashed border-[var(--admin-border)] px-6 py-16 text-center">
              <p className="font-mono text-[11px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
                Nothing filed under {category}
              </p>
              <button
                type="button"
                onClick={() => setCategory("All")}
                className={`mt-3 inline-flex min-h-11 items-center text-[13px] text-blue-400 transition-colors hover:text-blue-300 ${FOCUS_RING}`}
              >
                Show all posts
              </button>
            </div>
          ) : (
            <ol key={category}>
              {/* Featured — the newest post, full editorial treatment */}
              {showFeatured && (
                <li
                  id={featured.slug}
                  className="wiwi-list-in group relative scroll-mt-24 sm:pl-7"
                  style={{ "--i": 0 } as CSSProperties}
                >
                  <span
                    aria-hidden
                    className="absolute bottom-0 left-[5px] top-1 hidden w-px bg-[var(--admin-border)] sm:block"
                  />
                  <span
                    aria-hidden
                    className="absolute left-0 top-[7px] hidden size-[11px] rounded-full border border-blue-400 bg-blue-400/20 sm:block"
                  />
                  <p className="flex flex-wrap items-baseline gap-x-3 gap-y-1 font-mono text-[11px] tracking-[0.04em] text-[var(--admin-text-dim)]">
                    <span className="inline-flex items-center gap-1.5 uppercase tracking-[0.14em] text-blue-300/90">
                      <span aria-hidden className="size-1.5 rounded-full bg-blue-400" />
                      Latest
                    </span>
                    <span className={`uppercase tracking-[0.14em] ${featuredMeta.text}`}>
                      {featured.category}
                    </span>
                    <span>{formatDate(featured.date)}</span>
                    <span className="inline-flex items-center gap-1">
                      <Clock size={11} /> {featured.readMinutes} min read
                    </span>
                  </p>
                  <h3 className="mt-3 max-w-[34ch] text-[clamp(1.45rem,3.4vw,2rem)] font-semibold leading-[1.15] tracking-[-0.03em] text-[var(--admin-text)]">
                    <Link
                      to={`/blog/${featured.slug}`}
                      className={`transition-colors hover:text-blue-300 ${FOCUS_RING}`}
                    >
                      {featured.title}
                    </Link>
                  </h3>
                  <p className="mt-3 max-w-[58ch] text-[14px] leading-[1.75] text-[var(--admin-text-muted)]">
                    {featured.summary}
                  </p>
                  <Link
                    to={`/blog/${featured.slug}`}
                    className={`mt-4 inline-flex min-h-11 items-center gap-1.5 text-[13.5px] font-medium text-blue-400 transition-colors hover:text-blue-300 ${FOCUS_RING}`}
                  >
                    Read article
                    <ArrowRight
                      size={14}
                      className="transition-transform motion-safe:group-hover:translate-x-0.5"
                    />
                  </Link>
                </li>
              )}

              {/* Rest — numbered, date-keyed rows */}
              {rows.map((p, i) => {
                const meta = CATEGORY_META[p.category] ?? CATEGORY_FALLBACK;
                const index = (showFeatured ? 1 : 0) + i + 1;
                return (
                  <li
                    key={p.slug}
                    id={p.slug}
                    className="wiwi-list-in relative mt-8 scroll-mt-24 sm:pl-7"
                    style={{ "--i": index } as CSSProperties}
                  >
                    {i < rows.length - 1 && (
                      <span
                        aria-hidden
                        className="absolute bottom-0 left-[5px] top-1 hidden w-px bg-[var(--admin-border)] sm:block"
                      />
                    )}
                    <span
                      aria-hidden
                      className="absolute left-0 top-[7px] hidden size-[11px] rounded-full border border-white/20 bg-[var(--admin-bg)] sm:block"
                    />
                    <Link
                      to={`/blog/${p.slug}`}
                      className={`group block rounded-lg py-3 transition-colors hover:bg-white/[0.02] ${FOCUS_RING} sm:grid sm:grid-cols-[8.25rem_minmax(0,1fr)] sm:gap-6`}
                    >
                      <span className="mb-1 flex items-baseline gap-2 font-mono text-[12px] tracking-[0.02em] text-[var(--admin-text-dim)] sm:mb-0 sm:justify-end sm:pt-0.5">
                        <span className="text-[10px] tabular-nums text-[var(--admin-text-dim)]/70">
                          {pad(index)}
                        </span>
                        <span className="transition-colors group-hover:text-[var(--admin-text-muted)]">
                          {p.date}
                        </span>
                      </span>
                      <span className="block">
                        <span className="flex items-start justify-between gap-3">
                          <span className="block text-[15.5px] font-medium leading-snug tracking-[-0.01em] text-[var(--admin-text)] transition-colors group-hover:text-blue-300">
                            {p.title}
                          </span>
                          <ArrowUpRight
                            size={15}
                            aria-hidden
                            className="mt-1 shrink-0 text-[var(--admin-text-dim)] transition-colors group-hover:text-blue-400"
                          />
                        </span>
                        <span className="mt-1 block max-w-[62ch] text-[13px] leading-relaxed text-[var(--admin-text-muted)]">
                          {p.summary}
                        </span>
                        <span className="mt-2 flex flex-wrap items-baseline gap-x-3 gap-y-1 font-mono text-[10.5px] tracking-[0.04em] text-[var(--admin-text-dim)]">
                          <span
                            className={`inline-flex items-center gap-1.5 uppercase tracking-[0.14em] ${meta.text}`}
                          >
                            <span
                              aria-hidden
                              className={`size-1 rounded-full ${meta.dot}`}
                            />
                            {p.category}
                          </span>
                          <span className="inline-flex items-center gap-1">
                            <Clock size={10} /> {p.readMinutes} min read
                          </span>
                        </span>
                      </span>
                    </Link>
                  </li>
                );
              })}
            </ol>
          )}
        </section>
      </div>
    </div>
  );
}

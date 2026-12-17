// Guides detail — the per-tool setup manual for /guides/:slug. The header
// carries the tool's logo, dialect chips, and the concrete base-URL swap;
// the body is a numbered step timeline (code through the shared
// DetailCodeBlock); a sticky aside holds the step index, quick facts, and
// sibling guides; the footer walks prev/next through the catalog.

import { Link, useParams } from "react-router-dom";
import { ArrowLeft, ArrowRight, ArrowUpRight } from "lucide-react";
import { DetailCodeBlock, DetailNotFound, FactTable } from "@/components/detail-page";
import { GUIDES, ORIGINAL_URL } from "@/data/guides";
import { GuideLogo, SwapDiff } from "@/components/guides-shared";

export function GuideDetailPage() {
  const { slug } = useParams<{ slug: string }>();
  const idx = slug ? GUIDES.findIndex((g) => g.slug === slug) : -1;
  const guide = idx >= 0 ? GUIDES[idx] : undefined;

  if (!guide) {
    return <DetailNotFound backTo="/guides" backLabel="All guides" what="Guide" />;
  }

  const prev = GUIDES[(idx - 1 + GUIDES.length) % GUIDES.length];
  const next = GUIDES[(idx + 1) % GUIDES.length];
  const related = GUIDES.filter((g) => g.category === guide.category && g.slug !== guide.slug).slice(0, 4);

  return (
    <div className="mx-auto max-w-6xl px-1 pb-24">
      <Link
        to="/guides"
        className="inline-flex items-center gap-1.5 text-[13px] font-medium text-[var(--admin-text-dim)] transition-colors hover:text-blue-400"
      >
        <ArrowLeft size={14} aria-hidden /> All guides
      </Link>

      {/* ── header: logo, dialect, the swap ── */}
      <header className="mt-6 border-b border-white/[0.07] pb-10">
        <div className="flex flex-wrap items-center gap-5">
          <GuideLogo guide={guide} className="size-14" />
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-2.5">
              <span className="admin-badge admin-badge-blue">{guide.category}</span>
              <span className="rounded-full border border-white/[0.12] px-2.5 py-0.5 font-mono text-[10.5px] uppercase tracking-[0.12em] text-[var(--admin-text-dim)]">
                {guide.protocol} dialect
              </span>
              <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">{guide.minutes} min</span>
            </div>
            <h1 className="mt-2.5 text-[clamp(2.1rem,5vw,3.1rem)] font-bold leading-[1.02] tracking-[-0.04em] text-[var(--admin-text)]">
              {guide.title}
            </h1>
          </div>
        </div>
        <p className="mt-5 max-w-2xl text-[15px] leading-relaxed text-[var(--admin-text-muted)]">{guide.intro}</p>
        <div className="mt-7 max-w-2xl">
          <SwapDiff before={ORIGINAL_URL[guide.protocol]} after={guide.base} label="base url" copy />
        </div>
      </header>

      {/* ── step timeline + aside ── */}
      <div className="grid gap-10 pt-10 lg:grid-cols-[minmax(0,1fr)_300px]">
        <ol className="m-0 list-none p-0">
          {guide.steps.map((step, i) => (
            <li
              key={step.title}
              id={`step-${i + 1}`}
              className="grid scroll-mt-28 grid-cols-[2.25rem_1fr] gap-x-4 sm:grid-cols-[2.5rem_1fr] sm:gap-x-5"
            >
              <div className="flex flex-col items-center">
                <span className="flex h-9 w-9 shrink-0 items-center justify-center rounded-full border border-[var(--admin-border)] bg-white/[0.03] font-mono text-[12.5px] text-blue-300">
                  {i + 1}
                </span>
                {i < guide.steps.length - 1 && <span className="mt-1.5 w-px flex-1 bg-white/[0.08]" aria-hidden />}
              </div>
              <div className="min-w-0 space-y-3 pb-10 last:pb-0">
                <h2 className="m-0 text-[16.5px] font-semibold tracking-[-0.01em] text-[var(--admin-text)]">
                  {step.title}
                </h2>
                <p className="m-0 text-[14px] leading-relaxed text-[var(--admin-text-muted)]">{step.body}</p>
                {step.code && <DetailCodeBlock code={step.code.code} label={step.code.label} />}
              </div>
            </li>
          ))}
        </ol>

        <aside className="hidden lg:block">
          <div className="sticky top-[84px] space-y-6">
            <nav aria-label="On this page">
              <p className="admin-label mb-1.5">On this page</p>
              {guide.steps.map((s, i) => (
                <a
                  key={s.title}
                  href={`#step-${i + 1}`}
                  className="flex min-h-11 items-center gap-3 rounded-lg px-2 text-[13px] text-[var(--admin-text-muted)] transition-colors hover:bg-white/[0.04] hover:text-[var(--admin-text)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
                >
                  <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">
                    {String(i + 1).padStart(2, "0")}
                  </span>
                  {s.title}
                </a>
              ))}
            </nav>
            <FactTable
              title="At a glance"
              rows={[
                { label: "Dialect", value: guide.protocol + " API" },
                { label: "Base URL", value: <span className="font-mono text-[12px]">{guide.base}</span> },
                { label: "Credential", value: "Virtual key · sk-wiwi-…" },
                { label: "Setup", value: guide.minutes + " min" },
              ]}
            />
            {related.length > 0 && (
              <div>
                <p className="admin-label mb-1.5">Related guides</p>
                <ul className="m-0 list-none p-0">
                  {related.map((g) => (
                    <li key={g.slug}>
                      <Link
                        to={`/guides/${g.slug}`}
                        className="flex min-h-11 items-center gap-3 rounded-lg px-2 text-[13px] text-[var(--admin-text-muted)] transition-colors hover:bg-white/[0.04] hover:text-[var(--admin-text)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
                      >
                        <GuideLogo guide={g} className="size-7" />
                        <span className="min-w-0 truncate">{g.title}</span>
                        <ArrowUpRight size={13} className="ml-auto shrink-0 text-[var(--admin-text-dim)]" aria-hidden />
                      </Link>
                    </li>
                  ))}
                </ul>
              </div>
            )}
          </div>
        </aside>
      </div>

      {/* ── prev / next ── */}
      <nav aria-label="More guides" className="mt-16 grid gap-3 border-t border-white/[0.07] pt-10 sm:grid-cols-2 sm:gap-6">
        <Link
          to={`/guides/${prev.slug}`}
          className="flex min-h-16 flex-col justify-center gap-2 rounded-xl border border-white/[0.08] bg-white/[0.015] p-5 transition-colors hover:border-white/25 hover:bg-white/[0.03] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
        >
          <span className="flex items-center gap-1.5 font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
            <ArrowLeft size={12} aria-hidden /> Previous guide
          </span>
          <span className="flex items-center gap-2.5 text-[15px] font-semibold text-[var(--admin-text)]">
            <GuideLogo guide={prev} className="size-6" />
            {prev.title}
          </span>
        </Link>
        <Link
          to={`/guides/${next.slug}`}
          className="flex min-h-16 flex-col justify-center gap-2 rounded-xl border border-white/[0.08] bg-white/[0.015] p-5 text-right transition-colors hover:border-white/25 hover:bg-white/[0.03] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
        >
          <span className="flex items-center justify-end gap-1.5 font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
            Next guide <ArrowRight size={12} aria-hidden />
          </span>
          <span className="flex items-center justify-end gap-2.5 text-[15px] font-semibold text-[var(--admin-text)]">
            {next.title}
            <GuideLogo guide={next} className="size-6" />
          </span>
        </Link>
      </nav>
    </div>
  );
}

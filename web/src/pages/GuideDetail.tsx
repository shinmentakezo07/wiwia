// Guides detail — the per-tool setup manual for /guides/:slug. The header
// carries the tool's logo, dialect chips, and the concrete base-URL swap;
// the body is a numbered step timeline (code through the shared
// DetailCodeBlock) followed by a copy-paste probe that proves the swap
// before the tool's own setup finishes; a sticky aside holds the step
// index, quick facts, and sibling guides; the footer walks prev/next through
// the catalog with the reader's position in it.

import { Link, useParams } from "react-router-dom";
import { ArrowLeft, ArrowRight, ArrowUpRight } from "lucide-react";
import { DetailCodeBlock, DetailNotFound, FactTable } from "@/components/detail-page";
import { GUIDES, ORIGINAL_URL, guideCurl, guideEndpoint, guideProbeShape } from "@/data/guides";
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
  const endpoint = guideEndpoint(guide);

  return (
    <div className="mx-auto max-w-6xl px-1 pb-24">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <Link
          to="/guides"
          className="inline-flex min-h-11 items-center gap-1.5 text-[13px] font-medium text-[var(--admin-text-dim)] transition-colors hover:text-blue-400"
        >
          <ArrowLeft size={14} aria-hidden /> All guides
        </Link>
        <span className="font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
          {String(idx + 1).padStart(2, "0")} / {String(GUIDES.length).padStart(2, "0")}
        </span>
      </div>

      {/* ── header: logo, dialect, the swap ── */}
      <header className="scroll-reveal mt-6 border-b border-white/[0.07] pb-10">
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
        <div className="min-w-0">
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

          {/* ── verify: the shortest path from "configured" to "working" ── */}
          <section aria-labelledby="verify-title" className="scroll-reveal mt-2 border-t border-white/[0.07] pt-10">
            <div className="flex flex-wrap items-baseline justify-between gap-2">
              <h2 id="verify-title" className="text-[16.5px] font-semibold tracking-[-0.01em] text-[var(--admin-text)]">
                Verify the swap
              </h2>
              <code className="font-mono text-[11px] text-[var(--admin-text-dim)]">POST {endpoint}</code>
            </div>
            <p className="mt-2 max-w-2xl text-[14px] leading-relaxed text-[var(--admin-text-muted)]">
              Before opening {guide.title}, prove the gateway answers on this dialect. A 200 with a usage block means
              keys, routing and translation are all in place.
            </p>
            <div className="mt-4 space-y-3">
              <DetailCodeBlock code={guideCurl(guide)} label="terminal" />
              <div className="grid gap-3 sm:grid-cols-[1fr_auto_1fr] sm:items-stretch">
                <div className="min-w-0 rounded-xl border border-emerald-400/15 bg-emerald-400/[0.04] p-4">
                  <p className="font-mono text-[10px] uppercase tracking-[0.16em] text-emerald-300/70">200 returns</p>
                  <pre
                    tabIndex={0}
                    role="group"
                    aria-label="Example response body"
                    className="mt-2 overflow-x-auto font-mono text-[11.5px] leading-relaxed text-emerald-100/80 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-emerald-400/40"
                  >
                    {guideProbeShape(guide.protocol)}
                  </pre>
                </div>
                <div className="hidden items-center justify-center sm:flex" aria-hidden>
                  <ArrowRight size={16} className="text-[var(--admin-text-dim)]" />
                </div>
                <div className="min-w-0 rounded-xl border border-white/[0.08] bg-white/[0.02] p-4">
                  <p className="font-mono text-[10px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
                    If it fails
                  </p>
                  <ul className="mt-2 space-y-1.5 text-[12.5px] leading-relaxed text-[var(--admin-text-muted)]">
                    <li>
                      <span className="font-mono text-[11px] text-rose-300/80">401</span> — the virtual key is missing
                      or revoked; mint a new one.
                    </li>
                    <li>
                      <span className="font-mono text-[11px] text-rose-300/80">404</span> — the model name is not in
                      your wiwi model list.
                    </li>
                    <li>
                      <span className="font-mono text-[11px] text-rose-300/80">502</span> — the upstream provider
                      failed; retries and fallbacks already ran.
                    </li>
                  </ul>
                </div>
              </div>
            </div>
          </section>
        </div>

        <aside className="hidden lg:block">
          <div className="sticky top-[88px] space-y-6">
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
              <a
                href="#verify-title"
                className="flex min-h-11 items-center gap-3 rounded-lg px-2 text-[13px] text-[var(--admin-text-muted)] transition-colors hover:bg-white/[0.04] hover:text-[var(--admin-text)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
              >
                <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">
                  {String(guide.steps.length + 1).padStart(2, "0")}
                </span>
                Verify the swap
              </a>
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
      <nav aria-label="More guides" className="scroll-reveal mt-16 grid gap-3 border-t border-white/[0.07] pt-10 sm:grid-cols-2 sm:gap-6">
        <Link
          to={`/guides/${prev.slug}`}
          className="group flex min-h-16 flex-col justify-center gap-1.5 rounded-xl border border-white/[0.08] bg-white/[0.015] p-5 transition-colors hover:border-white/25 hover:bg-white/[0.03] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
        >
          <span className="flex items-center gap-1.5 font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
            <ArrowLeft size={12} aria-hidden /> Previous guide
          </span>
          <span className="flex items-center gap-2.5 text-[15px] font-semibold text-[var(--admin-text)]">
            <GuideLogo guide={prev} className="size-6" />
            {prev.title}
          </span>
          <span className="font-mono text-[10.5px] text-[var(--admin-text-dim)]">
            {prev.category} · {prev.minutes} min
          </span>
        </Link>
        <Link
          to={`/guides/${next.slug}`}
          className="group flex min-h-16 flex-col justify-center gap-1.5 rounded-xl border border-white/[0.08] bg-white/[0.015] p-5 text-right transition-colors hover:border-white/25 hover:bg-white/[0.03] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
        >
          <span className="flex items-center justify-end gap-1.5 font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
            Next guide <ArrowRight size={12} aria-hidden />
          </span>
          <span className="flex items-center justify-end gap-2.5 text-[15px] font-semibold text-[var(--admin-text)]">
            {next.title}
            <GuideLogo guide={next} className="size-6" />
          </span>
          <span className="font-mono text-[10.5px] text-[var(--admin-text-dim)]">
            {next.category} · {next.minutes} min
          </span>
        </Link>
      </nav>
    </div>
  );
}

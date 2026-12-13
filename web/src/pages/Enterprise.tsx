// Enterprise — marketing page for teams running the gateway at scale. The
// shared showcase band carries the hero, proof strip, and capability cards (it
// is also rendered on the landing page, which keeps the two in sync). Everything
// below it is page-only: how an engagement runs, what does and does not change,
// the questions procurement asks, and the closing CTA. No SLA, price, or
// customer claim appears here that the product cannot back.

import { Link } from "react-router-dom";
import { ArrowRight, Check, ChevronDown, Plus } from "lucide-react";
import { EnterpriseShowcase } from "@/components/landing/EnterpriseShowcase";
import { ClosingCta } from "@/components/ClosingCta";

const STEPS: { title: string; body: string }[] = [
  {
    title: "Scope call",
    body: "A short conversation about your traffic, providers, and what is blocking the rollout. We agree on what help is useful before any work starts.",
  },
  {
    title: "Architecture review",
    body: "Config, key pools, routing and failover, and the database shape for your volume and tenancy model.",
  },
  {
    title: "Rollout",
    body: "Hands-on help with deployment, Postgres, migration from your current gateway, and any custom adapter the plan calls for.",
  },
  {
    title: "Handoff",
    body: "Changes land in your config and your repository. You run it; priority triage stays on for issues that block you.",
  },
];

const UNCHANGED = [
  "The same MIT-licensed build — there is no enterprise edition",
  "Runs on your infrastructure; nothing has to leave your network",
  "Provider usage billed by your providers, to your own account",
  "No seat licence and no platform fee",
];

const ADDED = [
  "Deployment and migration assistance",
  "Custom provider adapter or wire-format work",
  "Priority triage on issues that block you",
  "Architecture review for multi-tenant or high-volume setups",
];

const FAQ: { q: string; a: string }[] = [
  {
    q: "Is there a separate enterprise build?",
    a: "No. Enterprise is help, not a different binary. You run the same MIT-licensed gateway, console, and database as everyone else.",
  },
  {
    q: "Do you host the gateway for us?",
    a: "No. wiwi has no hosted billing product. The gateway runs on your infrastructure, and the work is helping you deploy and operate it there.",
  },
  {
    q: "Can you add a provider the gateway does not support yet?",
    a: "Yes. New providers, wire formats, and translation rules are built against the adapter interface, the same way the built-in adapters are.",
  },
  {
    q: "How is Enterprise priced?",
    a: "It is scoped per engagement. There is no seat licence, no platform fee, and no per-token markup — your provider bill stays between you and your provider.",
  },
  {
    q: "What happens if we stop?",
    a: "Nothing breaks. You keep the same code, config, and data, and the gateway keeps running exactly as it did.",
  },
];

function SectionIntro(props: { index: string; title: string; body?: string }) {
  return (
    <div className="mb-7 flex flex-col gap-2 sm:flex-row sm:items-end sm:justify-between sm:gap-8">
      <div>
        <span className="font-mono text-[10px] uppercase tracking-[0.2em] text-blue-300/80">{props.index}</span>
        <h2 className="mt-2 text-[24px] font-semibold tracking-[-0.015em] text-[var(--admin-text)] sm:text-[28px]">
          {props.title}
        </h2>
      </div>
      {props.body && (
        <p className="max-w-sm text-[14px] leading-relaxed text-[var(--admin-text-muted)] sm:text-right">{props.body}</p>
      )}
    </div>
  );
}

export function EnterprisePage() {
  return (
    <div className="mx-auto max-w-6xl space-y-20 pb-16 sm:space-y-24">
      <EnterpriseShowcase headingLevel="h1" secondaryCta={{ label: "Read the docs", to: "/docs" }} />

      {/* ── how an engagement works ── */}
      <section className="scroll-reveal">
        <SectionIntro
          index=".01 · engagement"
          title="How an engagement works"
          body="Four steps, sized to what you actually need. Most teams only need one or two."
        />
        <ol className="grid grid-cols-1 gap-px overflow-hidden rounded-2xl border border-[var(--admin-border)] bg-[var(--admin-border)] sm:grid-cols-2 lg:grid-cols-4">
          {STEPS.map((step, i) => (
            <li key={step.title} className="relative bg-[var(--admin-surface)] p-6">
              <span className="flex size-8 items-center justify-center rounded-full border border-white/[0.1] bg-[#111111] font-mono text-[10px] tracking-[0.06em] text-blue-300">
                {String(i + 1).padStart(2, "0")}
              </span>
              <h3 className="mt-5 text-[15px] font-semibold tracking-[-0.01em] text-[var(--admin-text)]">{step.title}</h3>
              <p className="mt-2 text-[13px] leading-relaxed text-[var(--admin-text-muted)]">{step.body}</p>
            </li>
          ))}
        </ol>
      </section>

      {/* ── what changes, what doesn't ── */}
      <section className="scroll-reveal">
        <SectionIntro
          index=".02 · scope"
          title="What changes, and what doesn't"
          body="Enterprise adds people, not features you have to pay to unlock."
        />
        <div className="grid gap-4 md:grid-cols-2">
          <div className="rounded-2xl border border-[var(--admin-border)] bg-white/[0.015] p-6">
            <p className="admin-label">Stays the same</p>
            <ul className="mt-5 space-y-3">
              {UNCHANGED.map((item) => (
                <li key={item} className="flex items-start gap-3 text-[13.5px] leading-relaxed text-[var(--admin-text-muted)]">
                  <span className="mt-0.5 flex h-5 w-5 shrink-0 items-center justify-center rounded-full bg-emerald-400/10 ring-1 ring-emerald-400/25">
                    <Check size={11} strokeWidth={3} className="text-emerald-400" aria-hidden />
                  </span>
                  {item}
                </li>
              ))}
            </ul>
          </div>
          <div className="rounded-2xl border border-blue-400/20 bg-gradient-to-b from-blue-500/[0.06] to-violet-500/[0.03] p-6">
            <p className="admin-label">What Enterprise adds</p>
            <ul className="mt-5 space-y-3">
              {ADDED.map((item) => (
                <li key={item} className="flex items-start gap-3 text-[13.5px] leading-relaxed text-[var(--admin-text)]">
                  <span className="mt-0.5 flex h-5 w-5 shrink-0 items-center justify-center rounded-full bg-blue-400/10 ring-1 ring-blue-400/30">
                    <Plus size={11} strokeWidth={3} className="text-blue-300" aria-hidden />
                  </span>
                  {item}
                </li>
              ))}
            </ul>
            <Link
              to="/pricing"
              className="group mt-6 inline-flex items-center gap-1.5 rounded text-[13px] font-medium text-blue-300 hover:text-blue-200 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/60"
            >
              Compare with self-hosted
              <ArrowRight size={13} className="transition-transform duration-150 group-hover:translate-x-0.5" aria-hidden />
            </Link>
          </div>
        </div>
      </section>

      {/* ── FAQ ── */}
      <section className="scroll-reveal">
        <SectionIntro index=".03 · questions" title="Questions teams ask first" />
        <div className="space-y-3">
          {FAQ.map((item) => (
            <details
              key={item.q}
              className="group rounded-[14px] border border-[var(--admin-border)] bg-[var(--admin-surface)] px-5 py-1.5 transition-colors hover:border-[var(--admin-border-hover)] open:border-blue-400/25 open:bg-blue-500/[0.03]"
            >
              <summary className="flex min-h-12 cursor-pointer list-none items-center justify-between gap-4 text-[14px] font-medium text-[var(--admin-text)]">
                {item.q}
                <ChevronDown size={18} className="shrink-0 text-[var(--admin-text-dim)] transition-transform group-open:rotate-180" aria-hidden />
              </summary>
              <p className="mb-3 mt-1 border-l-2 border-blue-400/30 pl-4 text-[13px] leading-relaxed text-[var(--admin-text-muted)]">
                {item.a}
              </p>
            </details>
          ))}
        </div>
      </section>

      <ClosingCta
        eyebrow=".04 · start here"
        title="Run it yourself first. Call us when it matters."
        body="Enterprise starts from the same three commands as everyone else. Get the gateway running, then talk to us about what would make the rollout easier."
        primary={{ label: "Talk to us", to: "/contact" }}
        secondary={{ label: "See pricing", to: "/pricing" }}
        footnote="Same MIT build · no seat licence · no platform fee"
        commands={[
          { title: "Clone the repository", command: "git clone https://github.com/shinmentakezo07/wiwia && cd wiwia" },
          { title: "Prepare the config", command: "cp wiwi.yaml.example wiwi.yaml" },
          { title: "Start the gateway", command: "wiwi --config wiwi.yaml" },
        ]}
      />
    </div>
  );
}

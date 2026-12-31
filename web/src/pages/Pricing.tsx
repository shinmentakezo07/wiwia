// Pricing — the real model: the software is free and MIT-licensed, you pay
// your providers directly, and enterprise support is a conversation. There is
// no hosted billing product, so this page does not invent one.
//
// The page is built like a statement: ruled ledger rows, tabular figures, and
// one live calculation that puts a number on what a percentage markup would
// add. The interactive section is the page's signature — the rest is quiet so
// the zero-hero and the calculator stay legible.

import { useState } from "react";
import type { CSSProperties } from "react";
import { Link } from "react-router-dom";
import {
  ArrowRight,
  Building2,
  Check,
  ChevronDown,
  CreditCard,
  Minus,
  ReceiptText,
  Server,
  ShieldCheck,
  Terminal,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import { AnimatedNumber } from "@/components/AnimatedNumber";
import { Badge, Card } from "@/components/ui";
import { ClosingCta } from "@/components/ClosingCta";
import { HeroBeamBackdrop } from "@/components/HeroBeamBackdrop";
import { HERO_BEAMS_COMPACT } from "@/components/hero-beams";
import { trackSpotlight } from "@/lib/spotlight";

const cn = (...parts: (string | false | undefined)[]) => parts.filter(Boolean).join(" ");

const usd = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  maximumFractionDigits: 0,
});

// -- page data ---------------------------------------------------------------

interface Plan {
  icon: LucideIcon;
  name: string;
  tag: string;
  price: string;
  priceNote: string;
  summary: string;
  features: string[];
  footnote: string;
  cta: { label: string; to: string };
  featured?: boolean;
}

const PLANS: Plan[] = [
  {
    icon: Server,
    name: "Self-hosted",
    tag: "Run it yourself",
    price: "$0",
    priceNote: "forever, MIT-licensed",
    summary:
      "Run the gateway on your own machine or server. You pay providers at their own rates — wiwi adds nothing on top.",
    features: [
      "All 11 provider types and every inbound dialect",
      "Virtual keys, budgets, rate limits, and key pools",
      "Retries, cooldowns, fallbacks, and the optional health healer",
      "Request logs, usage analytics, Prometheus metrics, audit trail",
      "SQLite by default — Postgres and Redis when you want them",
      "MIT-licensed source — fork it, patch it, ship it",
    ],
    footnote: "No account · no card · one process",
    cta: { label: "Read the quickstart", to: "/docs" },
    featured: true,
  },
  {
    icon: Building2,
    name: "Enterprise",
    tag: "Support & custom work",
    price: "Custom",
    priceNote: "scoped per engagement",
    summary:
      "For teams that want help running the gateway, or need a provider adapter, translation rule, or deployment shape that does not exist yet.",
    features: [
      "Deployment and migration assistance",
      "Custom provider adapter or wire-format work",
      "Priority triage on issues that block you",
      "Architecture review for multi-tenant or high-volume setups",
      "No seat licence and no platform fee",
    ],
    footnote: "Scope first · same MIT build either way",
    cta: { label: "Contact us", to: "/contact" },
  },
];

const STATEMENT_ROWS: { label: string; note?: string; amount: string; muted?: boolean }[] = [
  { label: "Provider usage", note: "to your provider", amount: "$400.00", muted: true },
  { label: "Platform fee", amount: "$0.00" },
  { label: "Token markup", note: "0%", amount: "$0.00" },
  { label: "Per-seat licence", amount: "$0.00" },
];

type CompareMark = "yes" | "no" | string;
type CompareRow = {
  label: string;
  note: string;
  selfHosted: CompareMark;
  enterprise: CompareMark;
};
type CompareGroup = { title: string; rows: CompareRow[] };

const COMPARE_GROUPS: CompareGroup[] = [
  {
    title: "Pricing & licence",
    rows: [
      { label: "Software price", note: "The gateway, console, and site.", selfHosted: "Free", enterprise: "Free" },
      { label: "Licence", note: "Use, fork, and ship it.", selfHosted: "MIT", enterprise: "MIT" },
      { label: "Platform fee", note: "No per-token or seat markup.", selfHosted: "None", enterprise: "None" },
      { label: "Provider bill", note: "Paid to your provider account.", selfHosted: "Your providers", enterprise: "Your providers" },
    ],
  },
  {
    title: "What you run",
    rows: [
      { label: "Self-hosting", note: "Your infrastructure, your data.", selfHosted: "yes", enterprise: "yes" },
      { label: "Deployment assistance", note: "Setup, migration, and upgrades.", selfHosted: "Docs", enterprise: "Included" },
      { label: "Architecture review", note: "Multi-tenant and high-volume designs.", selfHosted: "no", enterprise: "Included" },
    ],
  },
  {
    title: "Support & custom work",
    rows: [
      { label: "Support channel", note: "Where help comes from.", selfHosted: "GitHub", enterprise: "Direct" },
      { label: "Response priority", note: "Blocking issues get triaged first.", selfHosted: "Best effort", enterprise: "Priority" },
      { label: "Custom adapter work", note: "New providers or wire shapes.", selfHosted: "Your team", enterprise: "Included" },
    ],
  },
];

const FAQ: { q: string; a: string }[] = [
  {
    q: "Is the gateway really free?",
    a: "Yes. The source is MIT-licensed and the whole platform — gateway, console, and public site — is in the repository. There is no paid tier of the software and no per-token markup.",
  },
  {
    q: "What do I actually pay for?",
    a: "Your provider usage, billed by the provider to your own account. wiwi forwards the request and reports the cost it computed from the pricing table; it never sits between you and the provider's invoice.",
  },
  {
    q: "Do I need a hosted account?",
    a: "No. You can run the gateway locally with SQLite in a few seconds. A hosted deployment is just the same binary with a Postgres URL and your provider keys in environment variables.",
  },
  {
    q: "What does Enterprise include?",
    a: "Hands-on help rather than a different build: deployment and migration work, custom provider adapters, priority triage, and architecture review. The software stays the same MIT-licensed code.",
  },
  {
    q: "Can I try it without installing anything?",
    a: "The playground on this site talks to a live gateway, and the docs walk through the three commands needed to run your own. Nothing requires a credit card.",
  },
];

const PRINCIPLES: { icon: LucideIcon; title: string; body: string }[] = [
  { icon: CreditCard, title: "No billing layer", body: "wiwi never holds a balance or resells tokens. Your provider account is the only account." },
  { icon: ShieldCheck, title: "No lock-in", body: "MIT licence, standard SQL, and a config file you own. Leave whenever you want." },
  { icon: Terminal, title: "Runs in one process", body: "No worker, queue, or control plane to operate alongside the gateway." },
];

const STATS: { value: string; label: string }[] = [
  { value: "$0", label: "Platform fee" },
  { value: "0%", label: "Token markup" },
  { value: "11", label: "Provider types" },
  { value: "MIT", label: "Open licence" },
];

// -- small pieces ------------------------------------------------------------

function SectionIntro(props: { index: string; title: string; id: string; body?: string }) {
  return (
    <div className="mb-8 flex flex-col gap-3 sm:mb-10 lg:flex-row lg:items-end lg:justify-between lg:gap-10">
      <div>
        <span className="font-mono text-[10px] uppercase tracking-[0.2em] text-blue-300/80">{props.index}</span>
        <h2
          id={props.id}
          className="mt-2 text-[26px] font-semibold tracking-[-0.02em] text-[var(--admin-text)] sm:text-[30px]"
        >
          {props.title}
        </h2>
      </div>
      {props.body && (
        <p className="max-w-md text-[13.5px] leading-relaxed text-[var(--admin-text-muted)] lg:text-right">
          {props.body}
        </p>
      )}
    </div>
  );
}

function CellMark({ value }: { value: CompareMark }) {
  if (value === "yes") {
    return (
      <span
        className="inline-flex size-6 items-center justify-center rounded-full border border-emerald-400/25 bg-emerald-400/10 align-middle"
        title="Included"
      >
        <Check size={13} className="text-emerald-400" aria-hidden />
        <span className="sr-only">Included</span>
      </span>
    );
  }
  if (value === "no") {
    return (
      <span
        className="inline-flex size-6 items-center justify-center rounded-full border border-white/[0.06] align-middle text-[var(--admin-text-dim)]"
        title="Not included"
      >
        <Minus size={13} aria-hidden />
        <span className="sr-only">Not included</span>
      </span>
    );
  }
  const long = value.length > 18;
  const strong = value === "Included" || value === "Priority" || value === "Direct";
  return (
    <span
      className={cn(
        "inline-flex max-w-full items-center justify-center rounded-md px-2 py-1 text-center text-[12.5px] leading-snug",
        long ? "bg-white/[0.03] text-[var(--admin-text-muted)]" : "font-medium text-[var(--admin-text)]",
        strong && "bg-violet-400/10 text-violet-200",
      )}
      title={value}
    >
      {value}
    </span>
  );
}

// -- hero statement ----------------------------------------------------------

function StatementPanel() {
  return (
    <div className="animate-hero-enter hero-enter-delay-2 relative mx-auto w-full max-w-[26rem] lg:mx-0 lg:ml-auto">
      {/* A soft pool of accent light so the panel reads as an object floating
          above the void-black hero, not as another boxed section. */}
      <div aria-hidden className="absolute -inset-8 rounded-[32px] bg-blue-500/[0.07] blur-3xl" />
      <div className="relative overflow-hidden rounded-2xl border border-white/[0.1] bg-[#060607] shadow-[0_30px_90px_-30px_rgba(0,0,0,0.95)]">
        <div aria-hidden className="wiwi-top-highlight absolute inset-x-0 top-0 h-px opacity-80" />

        <header className="flex items-center justify-between gap-3 border-b border-white/[0.07] px-5 py-3.5">
          <span className="flex items-center gap-2 font-mono text-[10px] uppercase tracking-[0.15em] text-[var(--admin-text-dim)]">
            <ReceiptText size={13} className="text-blue-300" aria-hidden />
            Example statement
          </span>
          <Badge tone="green">0% markup</Badge>
        </header>

        <div className="px-5 pb-5 pt-6">
          <p className="flex flex-wrap items-baseline gap-x-2.5 gap-y-1">
            <span className="bg-gradient-to-b from-white to-white/45 bg-clip-text font-mono text-[clamp(2.6rem,7vw,3.6rem)] font-semibold leading-none tracking-[-0.06em] text-transparent">
              $0.00
            </span>
            <span className="text-[12px] text-[var(--admin-text-muted)]">paid to wiwi, per month</span>
          </p>

          <dl className="mt-6 border-t border-white/[0.07]">
            {STATEMENT_ROWS.map((row) => (
              <div
                key={row.label}
                className="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-0.5 border-b border-white/[0.05] py-2.5 last:border-b-0"
              >
                <dt
                  className={cn(
                    "text-[12.5px]",
                    row.muted ? "text-[var(--admin-text-muted)]" : "text-[var(--admin-text)]",
                  )}
                >
                  <span className="block sm:inline">{row.label}</span>
                  {row.note && (
                    <span className="mt-0.5 block font-mono text-[9.5px] uppercase tracking-[0.1em] text-[var(--admin-text-dim)] sm:ml-2 sm:mt-0 sm:inline">
                      {row.note}
                    </span>
                  )}
                </dt>
                <dd
                  className={cn(
                    "font-mono text-[12.5px] tabular-nums",
                    row.muted ? "text-[var(--admin-text-muted)]" : "text-[var(--admin-text)]",
                  )}
                >
                  {row.amount}
                </dd>
              </div>
            ))}
          </dl>

          <p className="mt-4 flex items-start gap-2 rounded-lg border border-emerald-400/15 bg-emerald-400/[0.05] px-3 py-2 text-[11.5px] leading-snug text-emerald-200/90">
            <Check size={13} className="mt-0.5 shrink-0" aria-hidden />
            <span>
              The $400.00 goes straight to your provider account. Nothing is routed through wiwi.
            </span>
          </p>
        </div>

        <div className="flex items-center gap-2.5 border-t border-white/[0.07] bg-white/[0.015] px-5 py-3">
          <span className="font-mono text-[9px] uppercase tracking-[0.13em] text-[var(--admin-text-dim)]">
            Request path
          </span>
          <span className="flex flex-1 items-center gap-1.5" aria-hidden>
            <span className="text-[10.5px] text-[var(--admin-text-muted)]">app</span>
            <span className="pricing-rail flex-1" />
            <span className="rounded-full border border-blue-400/25 bg-blue-500/10 px-2 py-0.5 font-mono text-[9.5px] text-blue-200">
              wiwi $0
            </span>
            <span className="pricing-rail flex-1" />
            <span className="text-[10.5px] text-[var(--admin-text-muted)]">provider</span>
          </span>
        </div>
        <p className="sr-only">
          Requests go from your app through the wiwi gateway to your provider. The gateway fee is
          zero and provider usage is billed directly to your own provider account.
        </p>
      </div>
    </div>
  );
}

// -- the calculator ----------------------------------------------------------

const SPEND_MIN = 50;
const SPEND_MAX = 2000;
const SPEND_STEP = 10;
const DEFAULT_SPEND = 400;
const MARKUPS = [10, 20, 30] as const;
type Markup = (typeof MARKUPS)[number];

function MarkupMath() {
  const [spend, setSpend] = useState(DEFAULT_SPEND);
  const [markup, setMarkup] = useState<Markup>(20);

  const fee = (spend * markup) / 100;
  const total = spend + fee;
  const annualFee = fee * 12;
  const providerShare = (spend / total) * 100;
  const fill = ((spend - SPEND_MIN) / (SPEND_MAX - SPEND_MIN)) * 100;

  return (
    <Card className="overflow-hidden p-0">
      <div className="grid lg:grid-cols-[minmax(0,0.82fr)_minmax(0,1.18fr)]">
        {/* Controls */}
        <div className="p-6 sm:p-8">
          <label htmlFor="pricing-spend" className="admin-label">
            Monthly provider spend
          </label>
          <div className="mt-2 flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
            <span className="font-mono text-[clamp(1.9rem,4vw,2.5rem)] font-semibold leading-none tracking-[-0.04em] tabular-nums text-[var(--admin-text)]">
              <AnimatedNumber value={spend} format={usd.format} />
            </span>
            <span className="text-[12px] text-[var(--admin-text-dim)]">per month</span>
          </div>

          <input
            id="pricing-spend"
            type="range"
            min={SPEND_MIN}
            max={SPEND_MAX}
            step={SPEND_STEP}
            value={spend}
            onChange={(e) => setSpend(Number(e.target.value))}
            aria-valuetext={`${usd.format(spend)} per month`}
            className="pricing-range mt-2 w-full"
            style={{ "--fill": `${fill}%` } as CSSProperties}
          />
          <div className="mt-0.5 flex justify-between font-mono text-[10px] tabular-nums text-[var(--admin-text-dim)]">
            <span>{usd.format(SPEND_MIN)}</span>
            <span>{usd.format(SPEND_MAX)}</span>
          </div>

          <div className="mt-7">
            <span id="pricing-markup-label" className="admin-label">
              Hypothetical markup
            </span>
            <div
              role="group"
              aria-labelledby="pricing-markup-label"
              aria-describedby="pricing-markup-help"
              className="mt-2.5 grid grid-cols-3 gap-1.5 rounded-xl border border-[var(--admin-border)] bg-white/[0.02] p-1"
            >
              {MARKUPS.map((m) => {
                const selected = m === markup;
                return (
                  <button
                    key={m}
                    type="button"
                    aria-pressed={selected}
                    onClick={() => setMarkup(m)}
                    className={cn(
                      "min-h-11 rounded-lg font-mono text-[12.5px] tabular-nums transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50",
                      selected
                        ? "bg-blue-500/[0.16] text-blue-200 shadow-[inset_0_0_0_1px_rgba(96,165,250,0.35)]"
                        : "text-[var(--admin-text-muted)] hover:bg-white/[0.04] hover:text-[var(--admin-text)]",
                    )}
                  >
                    {m}%
                  </button>
                );
              })}
            </div>
            <p id="pricing-markup-help" className="mt-3 text-[12px] leading-relaxed text-[var(--admin-text-dim)]">
              The fee a percentage-markup gateway would add on every call. wiwi's own platform fee
              is $0 at every value.
            </p>
          </div>
        </div>

        {/* Result */}
        <div className="border-t border-[var(--admin-border)] bg-white/[0.012] p-6 sm:p-8 lg:border-l lg:border-t-0">
          <div aria-hidden className="space-y-7">
            <div>
              <div className="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1">
                <span className="text-[12.5px] text-[var(--admin-text-muted)]">
                  Provider bill, paid directly
                </span>
                <span className="font-mono text-[13.5px] tabular-nums text-[var(--admin-text)]">
                  {usd.format(spend)}
                  <span className="text-[11px] text-[var(--admin-text-dim)]">/mo</span>
                </span>
              </div>
              <div className="mt-2 h-2.5 overflow-hidden rounded-full bg-white/[0.05]">
                <div
                  className="pricing-bar h-full rounded-full bg-gradient-to-r from-zinc-500/70 to-zinc-400/60"
                  style={{ width: `${providerShare}%` }}
                />
              </div>
            </div>

            <div>
              <div className="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1">
                <span className="text-[12.5px] text-[var(--admin-text-muted)]">
                  With a {markup}% markup gateway
                </span>
                <span className="font-mono text-[13.5px] tabular-nums text-[var(--admin-text)]">
                  {usd.format(total)}
                  <span className="text-[11px] text-[var(--admin-text-dim)]">/mo</span>
                </span>
              </div>
              <div className="mt-2 flex h-2.5 overflow-hidden rounded-full bg-white/[0.05]">
                <div
                  className="pricing-bar h-full bg-gradient-to-r from-zinc-500/70 to-zinc-400/60"
                  style={{ width: `${providerShare}%` }}
                />
                <div className="pricing-fee pricing-bar h-full" style={{ width: `${100 - providerShare}%` }} />
              </div>
            </div>
          </div>

          <div className="mt-6 flex flex-wrap items-center gap-x-5 gap-y-2 text-[11px] text-[var(--admin-text-dim)]">
            <span className="inline-flex items-center gap-1.5">
              <span className="size-2 rounded-full bg-zinc-400/70" aria-hidden />
              Provider usage
            </span>
            <span className="inline-flex items-center gap-1.5">
              <span className="pricing-fee size-2 rounded-full" aria-hidden />
              Gateway fee
            </span>
          </div>

          <div className="mt-6 border-t border-white/[0.07] pt-5">
            <p className="admin-label">A {markup}% markup adds</p>
            <p className="mt-1.5 flex flex-wrap items-baseline gap-x-2">
              <span className="font-mono text-[clamp(1.9rem,4vw,2.6rem)] font-semibold leading-none tracking-[-0.04em] tabular-nums text-blue-300">
                +<AnimatedNumber value={annualFee} format={usd.format} />
              </span>
              <span className="text-[12px] text-[var(--admin-text-dim)]">a year</span>
            </p>
            <p className="mt-2 text-[12.5px] leading-relaxed text-[var(--admin-text-muted)]">
              {usd.format(fee)} a month on top of {usd.format(spend)}. With wiwi, that extra is{" "}
              <span className="font-medium text-emerald-300">$0.00</span>.
            </p>
            <p className="mt-3 font-mono text-[10px] uppercase tracking-[0.1em] text-[var(--admin-text-dim)]">
              Illustrative arithmetic · your provider bill is unchanged
            </p>
          </div>

          <p className="sr-only">
            At a {markup}% markup on {usd.format(spend)} a month, the fee is {usd.format(fee)} a
            month and {usd.format(annualFee)} a year. wiwi charges no platform fee.
          </p>
        </div>
      </div>
    </Card>
  );
}

// -- page --------------------------------------------------------------------

export function PricingPage() {
  return (
    <div className="mx-auto max-w-6xl space-y-16 pb-16 lg:space-y-24">
      {/* ───────── Hero ───────── */}
      <section
        aria-labelledby="pricing-heading"
        className="relative isolate overflow-hidden rounded-3xl border border-white/[0.08] bg-[#050506]"
      >
        <HeroBeamBackdrop beams={HERO_BEAMS_COMPACT} className="opacity-40" />
        <div aria-hidden className="hero-grid pointer-events-none absolute inset-0 opacity-[0.14]" />
        <div
          aria-hidden
          className="pointer-events-none absolute -left-24 top-0 h-80 w-[34rem] -translate-y-1/2 rounded-full bg-blue-500/[0.14] blur-[110px]"
        />
        <div
          aria-hidden
          className="pointer-events-none absolute -right-20 bottom-10 h-64 w-[26rem] rounded-full bg-violet-500/[0.1] blur-[100px]"
        />
        <div aria-hidden className="wiwi-top-highlight pointer-events-none absolute inset-x-0 top-0 h-px opacity-70" />

        <div className="relative grid items-center gap-10 px-5 pb-10 pt-12 sm:px-10 sm:pt-16 lg:grid-cols-[minmax(0,1.06fr)_minmax(0,0.94fr)] lg:gap-12 lg:px-12 lg:pb-12">
          <div className="animate-hero-enter text-center lg:text-left">
            <div className="flex flex-wrap items-center justify-center gap-x-3 gap-y-2 lg:justify-start">
              <Badge tone="green">
                <span className="mr-1 size-1.5 rounded-full bg-emerald-400 motion-safe:animate-pulse" aria-hidden />
                Free and open source
              </Badge>
              <span className="font-mono text-[11px] tracking-[0.06em] text-[var(--admin-text-dim)]">
                MIT · self-hosted
              </span>
            </div>

            <h1
              id="pricing-heading"
              className="mx-auto mt-6 max-w-[16ch] text-[clamp(2.3rem,4.6vw,3.9rem)] font-semibold leading-[1.03] tracking-[-0.045em] text-[var(--admin-text)] lg:mx-0"
            >
              Pay your providers.
              <span className="mt-1 block bg-gradient-to-r from-blue-300 via-violet-300 to-blue-200 bg-clip-text text-transparent">
                Not a gateway tax.
              </span>
            </h1>
            <p className="mx-auto mt-5 max-w-[52ch] text-[14.5px] leading-[1.75] text-[var(--admin-text-muted)] sm:text-[15.5px] lg:mx-0">
              The gateway is MIT-licensed and runs on your infrastructure. No platform fee, no
              credit balance, no per-token markup — just the provider bill you already pay.
            </p>

            <div className="mt-8 flex flex-col items-center justify-center gap-3 sm:flex-row lg:justify-start">
              <Link
                to="/docs"
                className="admin-btn admin-btn-primary min-h-11 w-full max-w-[16.5rem] justify-center px-6 sm:w-auto sm:max-w-none"
              >
                Start self-hosting
                <ArrowRight size={15} className="ml-2" aria-hidden />
              </Link>
              <Link
                to="/contact"
                className="admin-btn admin-btn-ghost min-h-11 w-full max-w-[16.5rem] justify-center px-6 sm:w-auto sm:max-w-none"
              >
                Talk about Enterprise
              </Link>
            </div>

            <ul className="mt-6 flex list-none flex-wrap items-center justify-center gap-x-5 gap-y-2 text-[12.5px] text-[var(--admin-text-muted)] lg:justify-start">
              {["Your keys stay yours", "SQLite or Postgres", "No account needed"].map((line) => (
                <li key={line} className="flex items-center gap-1.5">
                  <Check size={13} className="text-emerald-400" aria-hidden />
                  {line}
                </li>
              ))}
            </ul>
          </div>

          <StatementPanel />
        </div>

        {/* Stat strip */}
        <ul className="relative grid list-none grid-cols-2 border-t border-white/[0.07] bg-black/30 backdrop-blur-sm sm:grid-cols-4">
          {STATS.map((s, i) => (
            <li
              key={s.label}
              className={cn(
                "flex flex-col items-center gap-1 px-4 py-5",
                i % 2 === 1 && "border-l border-white/[0.06]",
                i >= 2 && "border-t border-white/[0.06] sm:border-t-0",
                i > 0 && "sm:border-l sm:border-white/[0.06]",
              )}
            >
              <span className="font-mono text-2xl font-semibold tabular-nums tracking-[-0.04em] text-[var(--admin-text)]">
                {s.value}
              </span>
              <span className="text-[10.5px] uppercase tracking-[0.12em] text-[var(--admin-text-dim)]">
                {s.label}
              </span>
            </li>
          ))}
        </ul>
      </section>

      {/* ───────── Plans ───────── */}
      <section aria-labelledby="plans-heading" className="scroll-reveal">
        <SectionIntro
          index=".01 · plans"
          id="plans-heading"
          title="Two ways to run wiwi"
          body="Same build, same licence. The only question is whether you want company while you run it."
        />

        <div className="grid items-stretch gap-5 lg:grid-cols-[minmax(0,1.12fr)_minmax(0,0.88fr)]">
          {PLANS.map((plan, i) => {
            const Icon = plan.icon;
            const primary = plan.featured;
            return (
              <div
                key={plan.name}
                className={cn("wiwi-plan-in rounded-2xl", primary ? "wiwi-conic-border" : "border border-white/[0.07]")}
                style={{ animationDelay: `${i * 90}ms` }}
              >
                <article
                  aria-labelledby={`plan-${i}`}
                  onPointerMove={trackSpotlight}
                  className={cn(
                    "wiwi-plan group relative flex h-full flex-col overflow-hidden bg-black p-6 sm:p-8",
                    primary ? "rounded-[15px]" : "rounded-2xl",
                  )}
                >
                  <div aria-hidden className="wiwi-plan-grid pointer-events-none absolute inset-0" />
                  {primary ? (
                    <div aria-hidden className="wiwi-plan-scan pointer-events-none absolute inset-x-0 top-0 h-px" />
                  ) : (
                    <div
                      aria-hidden
                      className="pointer-events-none absolute inset-x-0 top-0 h-px bg-gradient-to-r from-transparent via-violet-400/40 to-transparent"
                    />
                  )}

                  <header className="relative flex items-start justify-between gap-3">
                    <span className="flex items-center gap-3">
                      <span
                        className={cn(
                          "flex size-10 items-center justify-center rounded-xl border",
                          primary
                            ? "border-blue-400/25 bg-blue-500/10"
                            : "border-violet-400/20 bg-violet-500/[0.08]",
                        )}
                      >
                        <Icon size={17} className={primary ? "text-blue-300" : "text-violet-300"} aria-hidden />
                      </span>
                      <span>
                        <h3 id={`plan-${i}`} className="text-[15px] font-semibold text-[var(--admin-text)]">
                          {plan.name}
                        </h3>
                        <span className="mt-0.5 block font-mono text-[10px] uppercase tracking-[0.13em] text-[var(--admin-text-dim)]">
                          {plan.tag}
                        </span>
                      </span>
                    </span>
                    <span className="font-mono text-[10px] uppercase tracking-[0.1em] text-[var(--admin-text-dim)]">
                      .{String(i + 1).padStart(2, "0")}
                    </span>
                  </header>

                  <p className="relative mt-8 flex flex-wrap items-baseline gap-x-3 gap-y-1">
                    <span
                      className={cn(
                        "font-mono text-[clamp(2.75rem,6vw,4.25rem)] font-semibold leading-none tracking-[-0.06em] tabular-nums",
                        primary
                          ? "bg-gradient-to-b from-white to-white/40 bg-clip-text text-transparent"
                          : "text-[var(--admin-text)]",
                      )}
                    >
                      {plan.price}
                    </span>
                    <span className="text-[12.5px] text-[var(--admin-text-dim)]">{plan.priceNote}</span>
                  </p>
                  <p className="relative mt-4 max-w-[46ch] text-[13.5px] leading-relaxed text-[var(--admin-text-muted)]">
                    {plan.summary}
                  </p>

                  <p className="relative mt-8 flex items-center gap-3 font-mono text-[10px] uppercase tracking-[0.13em] text-[var(--admin-text-dim)]">
                    <span>{primary ? "Included" : "Everything in Self-hosted, plus"}</span>
                    <span aria-hidden className="h-px flex-1 bg-gradient-to-r from-white/[0.1] to-transparent" />
                  </p>
                  <ul className="relative mt-4 grid gap-x-6 gap-y-3 sm:grid-cols-2">
                    {plan.features.map((feature, j) => (
                      <li
                        key={feature}
                        className="wiwi-plan-in flex items-start gap-2.5 text-[12.5px] leading-snug text-[var(--admin-text-muted)]"
                        style={{ animationDelay: `${180 + i * 90 + j * 45}ms` }}
                      >
                        <Check
                          size={13}
                          className={cn("mt-0.5 shrink-0", primary ? "text-emerald-400" : "text-violet-300")}
                          aria-hidden
                        />
                        <span>{feature}</span>
                      </li>
                    ))}
                  </ul>

                  <div className="relative mt-auto pt-8">
                    <Link
                      to={plan.cta.to}
                      className={cn(
                        "admin-btn group/cta min-h-12 w-full gap-2",
                        primary ? "admin-btn-primary wiwi-shimmer" : "admin-btn-ghost",
                      )}
                    >
                      {plan.cta.label}
                      <ArrowRight
                        size={15}
                        className="transition-transform motion-safe:group-hover/cta:translate-x-0.5"
                        aria-hidden
                      />
                    </Link>
                    <p className="mt-3 text-center font-mono text-[9.5px] uppercase tracking-[0.1em] text-[var(--admin-text-dim)]">
                      {plan.footnote}
                    </p>
                  </div>
                </article>
              </div>
            );
          })}
        </div>
      </section>

      {/* ───────── The math ───────── */}
      <section aria-labelledby="math-heading" className="scroll-reveal">
        <SectionIntro
          index=".02 · the math"
          id="math-heading"
          title="Do the math"
          body="A percentage fee looks small per call. Slide your own bill and see what it compounds to over a year."
        />
        <MarkupMath />
      </section>

      {/* ───────── Principles ───────── */}
      <section aria-labelledby="why-heading" className="scroll-reveal">
        <h2 id="why-heading" className="sr-only">
          Why there is no fee
        </h2>
        <div className="grid overflow-hidden rounded-2xl border border-[var(--admin-border)] bg-[var(--admin-surface)] sm:grid-cols-3 sm:divide-x sm:divide-white/[0.05]">
          {PRINCIPLES.map((item, i) => {
            const Icon = item.icon;
            return (
              <div key={item.title} className="relative border-t border-white/[0.05] p-6 first:border-t-0 sm:border-t-0 sm:p-7">
                <div className="flex items-center justify-between">
                  <span className="flex size-9 items-center justify-center rounded-lg border border-blue-400/20 bg-blue-500/10">
                    <Icon size={16} className="text-blue-300" aria-hidden />
                  </span>
                  <span
                    aria-hidden
                    className="font-mono text-[30px] font-semibold leading-none tracking-[-0.05em] text-white/[0.05]"
                  >
                    {String(i + 1).padStart(2, "0")}
                  </span>
                </div>
                <h3 className="mt-5 text-[14.5px] font-semibold text-[var(--admin-text)]">{item.title}</h3>
                <p className="mt-2 text-[12.5px] leading-relaxed text-[var(--admin-text-muted)]">
                  {item.body}
                </p>
              </div>
            );
          })}
        </div>
      </section>

      {/* ───────── Compare ───────── */}
      <section aria-labelledby="compare-heading" className="scroll-reveal">
        <SectionIntro
          index=".03 · compare"
          id="compare-heading"
          title="Side by side"
          body="Same software, same licence. The difference is who does the work when you need something that isn't there yet."
        />

        <Card className="hidden overflow-hidden p-0 sm:block">
          <div
            tabIndex={0}
            role="region"
            aria-label="Self-hosted versus Enterprise comparison, scrollable"
            className="admin-scroll overflow-x-auto focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-400/50"
          >
            <table className="w-full min-w-[36rem] border-collapse text-left text-[13px]">
              <caption className="sr-only">
                Feature comparison between the free self-hosted gateway and Enterprise support
              </caption>
              <thead>
                <tr className="border-b border-[var(--admin-border)] bg-white/[0.02]">
                  <th scope="col" className="px-6 py-5 admin-label">
                    Capability
                  </th>
                  <th scope="col" className="w-[26%] border-t-2 border-t-blue-400 bg-blue-500/[0.06] px-5 py-4 text-center">
                    <span className="inline-flex items-center gap-1.5 font-semibold text-blue-300">
                      <Server size={14} aria-hidden />
                      Self-hosted
                    </span>
                    <span className="mt-1 block font-mono text-[9.5px] uppercase tracking-[0.12em] text-[var(--admin-text-dim)]">
                      $0 · MIT
                    </span>
                  </th>
                  <th scope="col" className="w-[26%] border-t-2 border-t-violet-400/60 px-5 py-4 text-center">
                    <span className="inline-flex items-center gap-1.5 font-medium text-[var(--admin-text)]">
                      <Building2 size={14} className="text-violet-300" aria-hidden />
                      Enterprise
                    </span>
                    <span className="mt-1 block font-mono text-[9.5px] uppercase tracking-[0.12em] text-[var(--admin-text-dim)]">
                      custom · scoped
                    </span>
                  </th>
                </tr>
              </thead>
              {COMPARE_GROUPS.map((group) => (
                <tbody key={group.title}>
                  <tr className="bg-white/[0.02]">
                    <th
                      scope="colgroup"
                      colSpan={3}
                      className="px-6 pb-2 pt-5 text-left font-mono text-[9.5px] font-semibold uppercase tracking-[0.16em] text-[var(--admin-text-dim)]"
                    >
                      {group.title}
                    </th>
                  </tr>
                  {group.rows.map((row) => (
                    <tr
                      key={row.label}
                      className="border-t border-[var(--admin-border)] transition-colors hover:bg-white/[0.025]"
                    >
                      <th scope="row" className="px-6 py-3.5 text-left font-normal">
                        <span className="block font-medium text-[var(--admin-text)]">{row.label}</span>
                        <span className="mt-0.5 block text-[12px] text-[var(--admin-text-dim)]">{row.note}</span>
                      </th>
                      <td className="bg-blue-500/[0.035] px-5 py-3.5 text-center">
                        <CellMark value={row.selfHosted} />
                      </td>
                      <td className="px-5 py-3.5 text-center">
                        <CellMark value={row.enterprise} />
                      </td>
                    </tr>
                  ))}
                </tbody>
              ))}
            </table>
          </div>
        </Card>

        {/* Phones: one grouped sheet per category */}
        <div className="space-y-4 sm:hidden">
          {COMPARE_GROUPS.map((group) => (
            <Card key={group.title} className="overflow-hidden p-0">
              <h3 className="border-b border-[var(--admin-border)] bg-white/[0.02] px-4 py-3 font-mono text-[9.5px] font-semibold uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
                {group.title}
              </h3>
              <dl>
                {group.rows.map((row) => (
                  <div key={row.label} className="border-t border-[var(--admin-border)] px-4 py-3.5 first:border-t-0">
                    <dt>
                      <span className="block text-[13px] font-medium text-[var(--admin-text)]">{row.label}</span>
                      <span className="mt-0.5 block text-[11.5px] leading-snug text-[var(--admin-text-dim)]">
                        {row.note}
                      </span>
                    </dt>
                    <dd className="mt-2 grid grid-cols-2 gap-2">
                      <div className="rounded-lg border border-blue-400/20 bg-blue-500/[0.05] px-2.5 py-2">
                        <span className="block font-mono text-[9px] uppercase tracking-[0.12em] text-blue-300">
                          Self-hosted
                        </span>
                        <span className="mt-1 block">
                          <CellMark value={row.selfHosted} />
                        </span>
                      </div>
                      <div className="rounded-lg border border-[var(--admin-border)] px-2.5 py-2">
                        <span className="block font-mono text-[9px] uppercase tracking-[0.12em] text-violet-300">
                          Enterprise
                        </span>
                        <span className="mt-1 block">
                          <CellMark value={row.enterprise} />
                        </span>
                      </div>
                    </dd>
                  </div>
                ))}
              </dl>
            </Card>
          ))}
        </div>
      </section>

      {/* ───────── FAQ ───────── */}
      <section
        aria-labelledby="faq-heading"
        className="scroll-reveal grid gap-8 lg:grid-cols-[minmax(0,0.6fr)_minmax(0,1.4fr)] lg:gap-14"
      >
        <div className="lg:sticky lg:top-24 lg:self-start">
          <span className="font-mono text-[10px] uppercase tracking-[0.2em] text-blue-300/80">.04 · FAQ</span>
          <h2
            id="faq-heading"
            className="mt-2 text-[26px] font-semibold tracking-[-0.02em] text-[var(--admin-text)] sm:text-[30px]"
          >
            Questions
          </h2>
          <p className="mt-2 max-w-[32ch] text-[13.5px] leading-relaxed text-[var(--admin-text-muted)]">
            Short answers about cost, hosting, and what Enterprise adds.
          </p>
          <Link
            to="/contact"
            className="mt-5 inline-flex min-h-11 items-center gap-1.5 text-[13px] font-medium text-blue-300 hover:text-blue-200"
          >
            Still unsure? Ask us
            <ArrowRight size={14} aria-hidden />
          </Link>
        </div>

        <Card className="overflow-hidden p-0">
          {FAQ.map((item, i) => (
            <details
              key={item.q}
              className="group border-t border-[var(--admin-border)] transition-colors first:border-t-0 open:bg-blue-500/[0.03]"
            >
              <summary className="flex min-h-14 cursor-pointer list-none items-center gap-3.5 px-5 py-4 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-400/50 sm:gap-4">
                <span className="w-5 shrink-0 font-mono text-[10px] tabular-nums tracking-[0.06em] text-blue-300/70">
                  {String(i + 1).padStart(2, "0")}
                </span>
                <span className="flex-1 text-[14px] font-medium leading-snug text-[var(--admin-text)]">
                  {item.q}
                </span>
                <span className="flex size-8 shrink-0 items-center justify-center rounded-full border border-white/[0.08] text-[var(--admin-text-dim)] transition-[transform,color,border-color] duration-200 group-open:rotate-180 group-open:border-blue-400/25 group-open:text-blue-300">
                  <ChevronDown size={15} aria-hidden />
                </span>
              </summary>
              <p className="mb-4 mr-5 max-w-[60ch] pl-[3.15rem] text-[13px] leading-relaxed text-[var(--admin-text-muted)] sm:pl-[3.4rem]">
                {item.a}
              </p>
            </details>
          ))}
        </Card>
      </section>

      <ClosingCta
        eyebrow=".05 · quickstart"
        title="Three commands, then every dialect answers."
        body="Point any OpenAI or Anthropic client at the gateway, mint a virtual key, and watch requests land in the console. No account, no billing screen."
        primary={{ label: "Read the quickstart", to: "/docs" }}
        secondary={{ label: "Self-hosting details", to: "/open-source" }}
        footnote="MIT-licensed · no phone-home · runs in one process"
        commands={[
          { title: "Prepare the config", command: "cp wiwi.yaml.example wiwi.yaml" },
          { title: "Start the gateway", command: "wiwi --config wiwi.yaml" },
          { title: "Mint a virtual key", command: "curl -X POST localhost:4000/admin/keys/generate \\\n  -H 'Authorization: Bearer $WIWI_MASTER_KEY' \\\n  -d '{\"alias\":\"dev\"}'" },
        ]}
      />
    </div>
  );
}

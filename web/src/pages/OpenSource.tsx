// Open Source — how to run the gateway yourself. Every command on this page is
// taken from the repository's own Docker/Compose setup and quickstart.
//
// Layout mirrors the Guides page so the public site reads as one system: an
// oversized headline over a framed terminal, a sticky chip bar of section
// jumps, chapters with large faint numerals, and a ledger whose hovered row
// drives a sticky inspector terminal on desktop (the same text is inline on
// touch, where the inspector is hidden).

import { useEffect, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { Link } from "react-router-dom";
import { ArrowRight, ArrowUpRight, Check, Github, Minus } from "lucide-react";
import { CopyButton } from "@/components/ui";
import { ClosingCta } from "@/components/ClosingCta";

const MONO = "ui-monospace, SFMono-Regular, Menlo, monospace";
const REPO_URL = "https://github.com/shinmentakezo07/wiwia";

const FOCUS_RING = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/40";
const FOCUS_RING_SOLID = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/50";

const REASONS: { title: string; short: string; description: string; detail: string[] }[] = [
  {
    title: "No vendor lock-in",
    short: "MIT, whole platform",
    description:
      "The whole platform is MIT-licensed. Fork it, audit it, and run it forever — no proprietary control plane you can be cut off from.",
    detail: ["Gateway, API, console and site are all MIT", "No closed control plane, no paid build", "Fork it if you outgrow it"],
  },
  {
    title: "Self-host the full stack",
    short: "One process",
    description:
      "Gateway, admin console, and public site ship as one process. Keep every request and key inside your own infrastructure.",
    detail: ["One process, port 4000", "SQLite by default, Postgres via DATABASE_URL", "Console served at the root"],
  },
  {
    title: "Data residency by default",
    short: "Stays in your network",
    description:
      "For regulated and privacy-sensitive teams, requests never have to leave your network or pass through a third party.",
    detail: ["Requests go straight to your providers", "Keys never leave your infrastructure", "No managed billing layer in the path"],
  },
  {
    title: "Inspect and extend",
    short: "Read it, change it",
    description:
      "Read the code, open a PR, or bend it to your stack. An LLM API gateway you can actually change beats one you can only call.",
    detail: ["Read every line that touches a request", "Open a PR or keep a private fork", "Bend routing and providers to your stack"],
  },
];

const PROOF: { value: string; label: string }[] = [
  { value: "MIT", label: "Licence" },
  { value: "12", label: "Provider types" },
  { value: "1", label: "Process to run" },
  { value: "0", label: "Platform fee" },
];

const FAQS: { question: string; answer: string }[] = [
  {
    question: "Is the gateway really open source?",
    answer:
      "Yes. The entire platform — gateway, API, dashboard, and public site — is licensed under MIT and free to self-host forever. There is no closed control plane and no paid build.",
  },
  {
    question: "What does the MIT license mean for my company?",
    answer:
      "You can run, modify, and redistribute the gateway, including inside a commercial product, as long as the copyright and permission notice are kept. There is no source-availability requirement and no enterprise licence to buy.",
  },
  {
    question: "How do I self-host the WIWI Gateway?",
    answer:
      "Copy wiwi.yaml.example to wiwi.yaml, set WIWI_MASTER_KEY and your provider keys, then run docker compose up --build (or install the package and run wiwi --config wiwi.yaml). The gateway listens on port 4000 and serves the console at the root.",
  },
  {
    question: "Do I need a hosted account?",
    answer:
      "No. Everything runs locally with SQLite by default; point DATABASE_URL at Postgres when you need it. There is no managed billing layer and no platform fee — you pay your providers directly.",
  },
  {
    question: "Which providers does the gateway support?",
    answer:
      "Twelve outbound provider types — OpenAI, Anthropic, Gemini, OpenRouter, NVIDIA NIM, GMI Cloud, B.AI, OpenCode, Cline, Hermes, IFM, and any OpenAI-compatible endpoint — through one OpenAI-compatible inbound API.",
  },
];

const COMPARISON: { name: string; scope: string; selfHost: boolean | "Partial"; us?: boolean }[] = [
  { name: "WIWI Gateway", scope: "Full platform (MIT)", selfHost: true, us: true },
  { name: "OpenRouter", scope: "Closed source", selfHost: false },
  { name: "Vercel AI Gateway", scope: "Closed source", selfHost: false },
  { name: "Cloudflare AI Gateway", scope: "Closed source", selfHost: false },
  { name: "Portkey", scope: "Gateway + parts (MIT)", selfHost: "Partial" },
  { name: "LiteLLM", scope: "Library/proxy (MIT)", selfHost: true },
];

const DOCKER_LINES: { text: string; comment?: boolean }[] = [
  { text: "cp wiwi.yaml.example wiwi.yaml" },
  { text: "# set WIWI_MASTER_KEY and your provider keys in wiwi.yaml", comment: true },
  { text: "docker compose up --build" },
  { text: "" },
  { text: "# or without Docker", comment: true },
  { text: "uv pip install -e ." },
  { text: "wiwi --config wiwi.yaml   # http://localhost:4000" },
];
const DOCKER_COMMAND = DOCKER_LINES.map((l) => l.text).join("\n");

const SECTIONS = [
  { id: "why", label: "Why" },
  { id: "self-host", label: "Self-host" },
  { id: "compare", label: "Compare" },
  { id: "faq", label: "FAQ" },
];

const LINK =
  "rounded text-[var(--admin-text)] underline decoration-white/20 underline-offset-4 hover:decoration-white/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/40";

/* ── shared bits ───────────────────────────────────────────────────────── */

function Terminal(props: { path: string; badge?: string; children: React.ReactNode; action?: React.ReactNode }) {
  return (
    <div className="min-w-0 overflow-hidden rounded-xl bg-[#050607] ring-1 ring-white/[0.08]">
      <div className="flex items-center gap-2 border-b border-white/[0.06] px-4 py-2.5">
        <span className="size-2.5 rounded-full bg-white/10" aria-hidden />
        <span className="size-2.5 rounded-full bg-white/10" aria-hidden />
        <span className="size-2.5 rounded-full bg-white/10" aria-hidden />
        <span className="ml-1.5 truncate font-mono text-[11px] text-[var(--admin-text-dim)]">{props.path}</span>
        {props.badge && (
          <span className="ml-auto shrink-0 rounded-full border border-white/10 px-2 py-0.5 font-mono text-[10px] uppercase tracking-[0.1em] text-[var(--admin-text-dim)]">
            {props.badge}
          </span>
        )}
        {props.action && <span className={props.badge ? "" : "ml-auto"}>{props.action}</span>}
      </div>
      {props.children}
    </div>
  );
}

function CommandBlock() {
  return (
    <pre className="overflow-x-auto p-5 text-[12.5px] leading-[1.8]" style={{ fontFamily: MONO }}>
      <code>
        {DOCKER_LINES.map((line, i) => (
          <span key={i} className="block">
            {line.text === "" ? (
              "\u00a0"
            ) : line.comment ? (
              <span className="text-[var(--admin-text-dim)]">{line.text}</span>
            ) : (
              <>
                <span aria-hidden className="select-none text-emerald-300/80">$ </span>
                <span className="text-zinc-200">{line.text}</span>
              </>
            )}
          </span>
        ))}
      </code>
    </pre>
  );
}

function Chapter(props: { num: string; title: string; hint?: string; id: string; right?: React.ReactNode }) {
  return (
    <div className="flex items-end justify-between gap-4 pb-4">
      <h2 id={props.id} className="m-0 flex items-baseline gap-3">
        <span className="font-mono text-[clamp(1.6rem,3vw,2.2rem)] leading-none text-white/[0.14]" aria-hidden>
          {props.num}
        </span>
        <span className="text-[clamp(1.5rem,3vw,2.2rem)] font-semibold tracking-[-0.03em] text-[var(--admin-text)]">
          {props.title}
        </span>
        {props.hint && (
          <span className="hidden font-mono text-[11px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)] md:inline">
            — {props.hint}
          </span>
        )}
      </h2>
      {props.right}
    </div>
  );
}

/* ── page ──────────────────────────────────────────────────────────────── */

export function OpenSourcePage() {
  const [sel, setSel] = useState(0);
  const [section, setSection] = useState(SECTIONS[0].id);
  const reason = REASONS[sel];

  // Highlight the chip of the section currently in view.
  useEffect(() => {
    if (typeof IntersectionObserver === "undefined") return;
    const els = SECTIONS.map((s) => document.getElementById(s.id)).filter((e): e is HTMLElement => !!e);
    const io = new IntersectionObserver(
      (entries) => {
        const hit = entries.filter((e) => e.isIntersecting).sort((a, b) => a.boundingClientRect.top - b.boundingClientRect.top)[0];
        if (hit) setSection(hit.target.id);
      },
      { rootMargin: "-20% 0px -65% 0px" },
    );
    els.forEach((el) => io.observe(el));
    return () => io.disconnect();
  }, []);

  const moveSel = (delta: number | "first" | "last") => {
    const idx =
      delta === "first" ? 0 : delta === "last" ? REASONS.length - 1 : Math.min(REASONS.length - 1, Math.max(0, sel + delta));
    setSel(idx);
    window.requestAnimationFrame(() => document.getElementById(`reason-row-${idx}`)?.focus());
  };
  const onLedgerKeyDown = (e: ReactKeyboardEvent<HTMLUListElement>) => {
    const keys: Record<string, number | "first" | "last"> = { ArrowDown: 1, ArrowUp: -1, Home: "first", End: "last" };
    const action = keys[e.key];
    if (action === undefined) return;
    e.preventDefault();
    moveSel(action);
  };

  return (
    <div className="mx-auto max-w-6xl px-1 pb-24">
      {/* ── hero ── */}
      <header className="border-b border-white/[0.07] pb-12 pt-8">
        <p className="font-mono text-[11px] uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">
          Open source — MIT · self-hostable · no platform fee
        </p>
        <h1 className="mt-6 max-w-4xl text-[clamp(2.9rem,8vw,6rem)] font-bold leading-[0.92] tracking-[-0.055em] text-[var(--admin-text)]">
          Read it. Run it.
          <br />
          <span className="bg-gradient-to-r from-white/70 to-white/20 bg-clip-text text-transparent">Own it.</span>
        </h1>
        <p className="mt-6 max-w-2xl text-[15px] leading-relaxed text-[var(--admin-text-muted)]">
          Route every dialect to twelve provider types through one API — and run the entire platform on your own
          infrastructure. Gateway, console and site ship as one MIT-licensed process.
        </p>
        <div className="mt-8 flex flex-wrap items-center gap-3">
          <a
            href={REPO_URL}
            target="_blank"
            rel="noopener noreferrer"
            className={`group inline-flex h-11 items-center gap-2 rounded-full bg-white px-6 text-[14px] font-semibold text-black transition-transform active:scale-[0.98] ${FOCUS_RING_SOLID}`}
          >
            <Github size={15} aria-hidden />
            View the source
            <ArrowRight size={15} className="transition-transform group-hover:translate-x-0.5" aria-hidden />
            <span className="sr-only">(opens in a new tab)</span>
          </a>
          <Link
            to="/docs"
            className={`inline-flex h-11 items-center rounded-full border border-white/[0.15] px-6 text-[14px] font-medium text-[var(--admin-text)] transition-colors hover:border-white/40 ${FOCUS_RING}`}
          >
            Read the quickstart
          </Link>
        </div>

        <div className="mt-10 max-w-2xl">
          <Terminal path="~/wiwia" badge="MIT" action={undefined}>
            <div className="guides-diff-in p-5 font-mono text-[12.5px] leading-[1.8]" style={{ fontFamily: MONO }}>
              <span className="block text-[var(--admin-text-dim)]"># the whole install</span>
              <span className="block">
                <span aria-hidden className="select-none text-emerald-300/80">$ </span>
                <span className="text-zinc-200">git clone {REPO_URL.replace("https://", "")}</span>
              </span>
              <span className="block">
                <span aria-hidden className="select-none text-emerald-300/80">$ </span>
                <span className="text-zinc-200">wiwi --config wiwi.yaml</span>
              </span>
              <span className="block text-emerald-200/70">+ gateway listening on http://localhost:4000</span>
            </div>
          </Terminal>
        </div>

        <dl className="mt-10 grid max-w-2xl grid-cols-2 gap-y-6 sm:grid-cols-4">
          {PROOF.map((stat) => (
            <div key={stat.label}>
              <dd className="text-[clamp(1.6rem,3vw,2.2rem)] font-bold leading-none tracking-[-0.04em] text-[var(--admin-text)]">
                {stat.value}
              </dd>
              <dt className="mt-2 font-mono text-[10.5px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
                {stat.label}
              </dt>
            </div>
          ))}
        </dl>
      </header>

      {/* ── sticky chip bar (sits in the flow on phones) ── */}
      <div className="z-30 -mx-1 border-b border-white/[0.07] bg-[#000000d9] px-1 backdrop-blur-xl lg:sticky lg:top-[80px]">
        <nav aria-label="Jump to section" className="-mx-1 flex min-w-0 gap-2 overflow-x-auto px-1 py-2.5">
          {SECTIONS.map((s) => {
            const on = section === s.id;
            return (
              <a
                key={s.id}
                href={`#${s.id}`}
                aria-current={on ? "true" : undefined}
                className={`inline-flex h-11 shrink-0 items-center rounded-full border px-4 text-[13px] font-medium transition-colors ${FOCUS_RING} ${
                  on
                    ? "border-white bg-white text-black"
                    : "border-white/[0.12] text-[var(--admin-text-muted)] hover:border-white/30 hover:text-[var(--admin-text)]"
                }`}
              >
                {s.label}
              </a>
            );
          })}
        </nav>
      </div>

      {/* ── 01 why: ledger + sticky inspector ── */}
      <section id="why" aria-labelledby="why-h" className="scroll-mt-40 pt-14">
        <Chapter id="why-h" num="01" title="Why it matters" hint="no black boxes" />
        <div className="grid gap-10 lg:grid-cols-[minmax(0,1fr)_400px]">
          <ul className="m-0 list-none p-0" onKeyDown={onLedgerKeyDown}>
            {REASONS.map((r, i) => {
              const on = i === sel;
              return (
                <li key={r.title} className="border-t border-white/[0.08]">
                  <button
                    id={`reason-row-${i}`}
                    type="button"
                    aria-pressed={on}
                    onMouseEnter={() => setSel(i)}
                    onFocus={() => setSel(i)}
                    onClick={() => setSel(i)}
                    className="group grid min-h-[68px] w-full grid-cols-[2rem_1fr_auto] items-center gap-4 rounded-lg py-3 text-left transition-colors focus-visible:bg-white/[0.04] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
                  >
                    <span className={`font-mono text-[11px] tabular-nums transition-colors ${on ? "text-white" : "text-[var(--admin-text-dim)]"}`}>
                      {String(i + 1).padStart(2, "0")}
                    </span>
                    <span className="min-w-0">
                      <span
                        className={`block text-[clamp(1.2rem,2.4vw,1.6rem)] font-semibold tracking-[-0.03em] transition-[color,transform] duration-200 ${
                          on ? "text-white motion-safe:translate-x-1" : "text-[var(--admin-text-muted)]"
                        }`}
                      >
                        {r.title}
                      </span>
                      {/* touch: the inspector is hidden, so the sentence is inline */}
                      <span className="mt-1 block text-[13px] leading-relaxed text-[var(--admin-text-muted)] lg:hidden">
                        {r.description}
                      </span>
                    </span>
                    <span className="flex items-center gap-3 font-mono text-[11px] text-[var(--admin-text-dim)]">
                      <span className="hidden sm:inline">{r.short}</span>
                      <ArrowUpRight
                        size={16}
                        className={`transition-[color,transform] ${on ? "text-white motion-safe:-translate-y-0.5 motion-safe:translate-x-0.5" : ""}`}
                        aria-hidden
                      />
                    </span>
                  </button>
                </li>
              );
            })}
            <li className="border-t border-white/[0.08]" aria-hidden />
            <p className="mt-2 hidden font-mono text-[10.5px] text-[var(--admin-text-dim)] lg:block" aria-hidden>
              ↑ ↓ browse
            </p>
          </ul>

          <aside aria-label="Reason detail" className="hidden lg:block">
            <div className="sticky top-[168px]">
              <Terminal path={`~/why/${String(sel + 1).padStart(2, "0")}`} badge="MIT">
                <div key={sel} className="guides-diff-in p-6">
                  <p className="text-[19px] font-semibold tracking-[-0.02em] text-[var(--admin-text)]">{reason.title}</p>
                  <p className="mt-3 text-[13.5px] leading-relaxed text-[var(--admin-text-muted)]">{reason.description}</p>
                  <ol className="mt-5 space-y-2 text-[13px] text-[var(--admin-text-muted)]">
                    {reason.detail.map((d, n) => (
                      <li key={d} className="flex gap-3">
                        <span className="font-mono text-[11px] leading-5 text-[var(--admin-text-dim)]">0{n + 1}</span>
                        {d}
                      </li>
                    ))}
                  </ol>
                </div>
              </Terminal>
            </div>
          </aside>
        </div>
      </section>

      {/* ── 02 self-host ── */}
      <section id="self-host" aria-labelledby="self-host-h" className="scroll-mt-40 pt-20">
        <Chapter id="self-host-h" num="02" title="Self-host" hint="one command" />
        <div className="max-w-3xl">
          <Terminal path="~/wiwia" action={<CopyButton text={DOCKER_COMMAND} className="min-h-11" />}>
            <CommandBlock />
          </Terminal>
          <p className="mt-4 text-[13px] text-[var(--admin-text-muted)]">
            Gateway, console, and public site in one process. The full configuration reference is in{" "}
            <Link to="/docs" className={LINK}>
              the docs
            </Link>
            .
          </p>
        </div>
      </section>

      {/* ── 03 compare ── */}
      <section id="compare" aria-labelledby="compare-h" className="scroll-mt-40 pt-20">
        <Chapter id="compare-h" num="03" title="Open vs closed" hint="the landscape" />
        <div className="max-w-3xl overflow-x-auto">
          <table className="w-full min-w-[420px] text-left text-[13px]">
            <caption className="sr-only">Open-source scope and self-hosting across LLM gateways</caption>
            <thead>
              <tr>
                <th scope="col" className="px-1 py-3 font-mono text-[10.5px] font-normal uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">Gateway</th>
                <th scope="col" className="px-3 py-3 font-mono text-[10.5px] font-normal uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">Open-source scope</th>
                <th scope="col" className="px-1 py-3 text-center font-mono text-[10.5px] font-normal uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">Self-host</th>
              </tr>
            </thead>
            <tbody>
              {COMPARISON.map((row) => (
                <tr key={row.name} className="border-t border-white/[0.08]">
                  <th
                    scope="row"
                    className={`px-1 py-4 text-[clamp(1.05rem,2vw,1.3rem)] font-semibold tracking-[-0.02em] ${row.us ? "text-white" : "text-[var(--admin-text-muted)]"}`}
                  >
                    {row.name}
                  </th>
                  <td className="px-3 py-4 text-[var(--admin-text-muted)]">{row.scope}</td>
                  <td className="px-1 py-4 text-center">
                    {row.selfHost === true ? (
                      <>
                        <Check className="inline h-4 w-4 text-emerald-300" aria-hidden />
                        <span className="sr-only">Yes</span>
                      </>
                    ) : row.selfHost === false ? (
                      <>
                        <Minus className="inline h-4 w-4 text-[var(--admin-text-dim)]" aria-hidden />
                        <span className="sr-only">No</span>
                      </>
                    ) : (
                      <span className="text-amber-200/90">{row.selfHost}</span>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          {/* The comparison lives on one page that covers every vendor; /compare/<vendor>
              has no route and would bounce to the landing page. */}
          <p className="mt-4 text-[13px] text-[var(--admin-text-muted)]">
            Most gateways open-source a router at best. We open-source the whole platform.{" "}
            <Link to="/compare" className={`inline-flex items-center gap-1 ${LINK}`}>
              Full comparison <ArrowRight size={12} aria-hidden />
            </Link>
          </p>
        </div>
      </section>

      {/* ── 04 faq ── */}
      <section id="faq" aria-labelledby="faq-h" className="scroll-mt-40 pt-20">
        <Chapter id="faq-h" num="04" title="Licensing & self-hosting" hint="faq" />
        <div className="max-w-3xl border-b border-white/[0.08]">
          {FAQS.map((item) => (
            <details key={item.question} className="group border-t border-white/[0.08] [&_summary::-webkit-details-marker]:hidden">
              <summary className={`flex min-h-[56px] cursor-pointer list-none items-center justify-between gap-4 rounded-lg py-3 text-[clamp(1rem,2vw,1.2rem)] font-semibold tracking-[-0.02em] text-[var(--admin-text-muted)] transition-colors hover:text-white group-open:text-white ${FOCUS_RING}`}>
                {item.question}
                <span
                  className="flex size-7 shrink-0 items-center justify-center rounded-full border border-white/[0.12] text-[var(--admin-text-dim)] transition-transform duration-200 group-open:rotate-45 motion-reduce:transition-none"
                  aria-hidden
                >
                  +
                </span>
              </summary>
              <p className="max-w-2xl pb-5 text-[14px] leading-relaxed text-[var(--admin-text-muted)]">{item.answer}</p>
            </details>
          ))}
        </div>
        <p className="mt-4 text-[13px] text-[var(--admin-text-muted)]">
          Still unsure?{" "}
          <Link to="/contact" className={LINK}>
            Ask us directly
          </Link>
          .
        </p>
      </section>

      <div className="pt-20">
        <ClosingCta
          eyebrow=".05 · get started"
          title="Own the whole stack, not a seat on someone else's."
          body="Gateway, console, and public site ship as one process under MIT. Clone it, run it, and keep every request and key inside your own infrastructure."
          primary={{ label: "Read the quickstart", to: "/docs" }}
          secondary={{ label: "See pricing", to: "/pricing" }}
          footnote="No proprietary control plane. No seat licence. Fork it if you outgrow it."
          commands={[
            { title: "Clone the repository", command: `git clone ${REPO_URL} && cd wiwia` },
            { title: "Prepare the config", command: "cp wiwi.yaml.example wiwi.yaml" },
            { title: "Start the gateway", command: "wiwi --config wiwi.yaml" },
          ]}
        />
      </div>
    </div>
  );
}

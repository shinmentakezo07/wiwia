// HeroConsole — illustrative "change one line" card for the landing hero.
// Static, decorative content: nothing here is live data.

import { RefreshCw, ShieldCheck } from "lucide-react";
import { OpenAIIcon, AnthropicIcon } from "@/components/AnimatedBeam";

type Tone = "ctx" | "del" | "add";

const CODE: { tone: Tone; text: string }[] = [
  { tone: "ctx", text: "client = OpenAI(" },
  { tone: "del", text: '    base_url="https://api.openai.com/v1",' },
  { tone: "add", text: '    base_url="https://your-wiwi/v1",' },
  { tone: "add", text: '    api_key="vk_...",  # virtual key' },
  { tone: "ctx", text: ")" },
];

const TONE_CLASS: Record<Tone, string> = {
  ctx: "text-[var(--admin-text-muted)]",
  del: "bg-rose-500/10 text-rose-300/90",
  add: "bg-emerald-500/10 text-emerald-300",
};
const GUTTER: Record<Tone, string> = { ctx: " ", del: "-", add: "+" };

export function HeroConsole() {
  return (
    <div
      className="hero-console animate-hero-enter hero-enter-delay-2 relative mx-auto w-full max-w-xl"
      aria-label="Example: point an OpenAI client at wiwi and get routed to Anthropic"
    >
      <div className="pointer-events-none absolute -inset-8 rounded-[32px] bg-gradient-to-br from-brand-500/25 via-transparent to-cyan-500/20 blur-3xl" aria-hidden />

      <div className="hero-preview relative text-left">
        <div className="flex items-center gap-2 border-b border-white/[0.06] px-4 py-2.5">
          <span className="h-2.5 w-2.5 rounded-full bg-rose-400/60" />
          <span className="h-2.5 w-2.5 rounded-full bg-amber-400/60" />
          <span className="h-2.5 w-2.5 rounded-full bg-emerald-400/60" />
          <span className="ml-2 font-mono text-[11.5px] text-[var(--admin-text-dim)]">app.py — change one line</span>
        </div>

        <pre className="overflow-x-auto py-3 font-mono text-[12.5px] leading-[1.7]">
          {CODE.map((l, i) => (
            <div key={i} className={`flex gap-3 px-4 ${TONE_CLASS[l.tone]}`}>
              <span className="w-3 select-none opacity-60">{GUTTER[l.tone]}</span>
              <code>{l.text}</code>
            </div>
          ))}
        </pre>

        <div className="flex items-center gap-3 border-y border-white/[0.06] bg-white/[0.015] px-4 py-4">
          <div className="flex items-center gap-2 rounded-full border border-white/[0.08] bg-white/[0.03] px-3 py-1.5 text-[12px] text-[var(--admin-text)]">
            <OpenAIIcon className="h-3.5 w-3.5" /> OpenAI SDK
          </div>
          <div className="hero-flow-line" aria-hidden><span className="hero-flow-dot" /></div>
          <div className="rounded-full bg-gradient-to-b from-brand-400 to-brand-700 px-3.5 py-1.5 text-[12px] font-semibold text-white shadow-lg shadow-brand-600/30">wiwi</div>
          <div className="hero-flow-line" aria-hidden><span className="hero-flow-dot hero-flow-dot-2" /></div>
          <div className="flex items-center gap-2 rounded-full border border-white/[0.08] bg-white/[0.03] px-3 py-1.5 text-[12px] text-[var(--admin-text)]">
            <AnthropicIcon className="h-3.5 w-3.5" /> Anthropic
          </div>
        </div>

        <div className="space-y-2 px-4 py-3.5 font-mono text-[12.5px] leading-relaxed">
          <div className="hero-trace-row flex flex-wrap items-center gap-x-3">
            <span className="w-9 text-[var(--admin-text-dim)]">in</span>
            <span className="text-cyan-300">openai</span>
            <span className="text-[var(--admin-text-muted)]">POST /v1/chat/completions</span>
          </div>
          <div className="hero-trace-row flex flex-wrap items-center gap-x-3">
            <span className="w-9 text-[var(--admin-text-dim)]">ir</span>
            <span className="text-violet-300">canonical request</span>
            <span className="text-[var(--admin-text-muted)]">virtual key ✓ · budget ✓</span>
          </div>
          <div className="hero-trace-row flex flex-wrap items-center gap-x-3">
            <span className="w-9 text-[var(--admin-text-dim)]">try</span>
            <span className="text-amber-300">key-1 · 429</span>
            <span className="text-[var(--admin-text-muted)]">→ retry on key-2 ✓</span>
          </div>
          <div className="hero-trace-row flex flex-wrap items-center gap-x-3">
            <span className="w-9 text-[var(--admin-text-dim)]">out</span>
            <span className="text-emerald-300">anthropic</span>
            <span className="text-[var(--admin-text-muted)]">streamed back as OpenAI chunks</span>
          </div>
        </div>
      </div>

      <div className="hero-float absolute -right-3 -top-4 hidden items-center gap-1.5 rounded-full border border-white/[0.1] bg-[rgba(12,12,14,0.85)] px-3 py-1.5 text-[11.5px] font-medium text-emerald-300 shadow-lg backdrop-blur sm:flex" aria-hidden>
        <RefreshCw size={12} /> auto-retry
      </div>
      <div className="hero-float hero-float-2 absolute -bottom-4 -left-3 hidden items-center gap-1.5 rounded-full border border-white/[0.1] bg-[rgba(12,12,14,0.85)] px-3 py-1.5 text-[11.5px] font-medium text-violet-300 shadow-lg backdrop-blur sm:flex" aria-hidden>
        <ShieldCheck size={12} /> budget guard
      </div>
    </div>
  );
}

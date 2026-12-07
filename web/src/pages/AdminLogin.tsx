// Admin sign-in — separated from the regular account Login page. Lives on
// its own route so the master key never shares a form (or a URL) with
// everyday username/password sign-in. Same split-panel shell and card
// styling as Login/Signup for visual continuity.

import { useEffect, useRef, useState } from "react";
import { Link, useNavigate } from "react-router-dom";
import {
  ArrowRight,
  CheckCircle2,
  Eye,
  EyeOff,
  Loader2,
  ShieldCheck,
  TriangleAlert,
} from "lucide-react";
import { useAuth } from "@/api/auth";
import {
  AnimatedBeam,
  AnthropicIcon,
  GeminiIcon,
  MoonshotIcon,
  OpenAIIcon,
} from "@/components/AnimatedBeam";

const PROVIDERS = [
  { label: "OpenAI", Icon: OpenAIIcon, from: "#60a5fa", to: "#a5b4fc" },
  { label: "Anthropic", Icon: AnthropicIcon, from: "#a5b4fc", to: "#c4b5fd" },
  { label: "Gemini", Icon: GeminiIcon, from: "#8b5cf6", to: "#60a5fa" },
  { label: "Moonshot", Icon: MoonshotIcon, from: "#818cf8", to: "#c4b5fd" },
];

const SIGNALS = [
  "Full administrative access",
  "Provider, routing & budget controls",
  "Audit log & account management",
];

export function AdminLoginPage() {
  const { loginWithMaster } = useAuth();
  const navigate = useNavigate();
  const [key, setKey] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [showKey, setShowKey] = useState(false);
  const [capsLock, setCapsLock] = useState(false);
  const keyRef = useRef<HTMLInputElement>(null);
  const retryRef = useRef(false);

  // Same rule as Login/Signup: autofocus only on hover-capable devices so
  // touch users don't get the keyboard popped over the page uninvited.
  useEffect(() => {
    if (window.matchMedia("(hover: hover)").matches) keyRef.current?.focus();
  }, []);

  // A rejected key selects the field for a quick retype, after the busy=false
  // render re-enables it — a disabled field silently drops .focus().
  useEffect(() => {
    if (busy || !retryRef.current) return;
    retryRef.current = false;
    keyRef.current?.focus();
    keyRef.current?.select();
  }, [busy]);

  // Beam refs (4 providers → hub) for the showcase diagram.
  const showcaseRef = useRef<HTMLDivElement>(null);
  const hubRef = useRef<HTMLDivElement>(null);
  const nodeRefs = [
    useRef<HTMLDivElement>(null),
    useRef<HTMLDivElement>(null),
    useRef<HTMLDivElement>(null),
    useRef<HTMLDivElement>(null),
  ];

  // Password managers and OS layouts make a stray Caps Lock easy to miss in a
  // masked field — surface it inline rather than letting a sign-in fail
  // silently against the wrong case.
  function handleCapsLock(e: React.KeyboardEvent<HTMLInputElement>) {
    if (typeof e.getModifierState === "function") {
      setCapsLock(e.getModifierState("CapsLock"));
    }
  }

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    if (busy) return;
    if (!key.trim()) {
      setError("Enter the gateway master key.");
      keyRef.current?.focus();
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await loginWithMaster(key.trim());
      navigate("/console", { replace: true });
    } catch (err) {
      setError(err instanceof Error ? err.message : "Sign-in failed");
      retryRef.current = true;
    } finally {
      setBusy(false);
    }
  }

  const node = (idx: number) => {
    const prov = PROVIDERS[idx];
    const Icon = prov.Icon;
    return (
      <div key={prov.label} ref={nodeRefs[idx]} className="relative z-10 flex flex-col items-center gap-1.5">
        <span className="lg-node-breathe pointer-events-none absolute inset-0 rounded-2xl" />
        <div
          className="flex items-center justify-center rounded-2xl border border-white/[0.1] bg-black/70 shadow-[0_12px_40px_-16px_rgba(0,0,0,0.9)] backdrop-blur-sm"
          style={{ width: "var(--lg-node)", height: "var(--lg-node)" }}
          title={prov.label}
        >
          <Icon className="h-6 w-6 text-zinc-100" />
        </div>
        <span className="text-[10px] font-medium tracking-wide text-zinc-400">{prov.label}</span>
      </div>
    );
  };

  return (
    <div data-admin className="lg-root min-h-[100dvh] text-white">
      <div className="lg-backdrop" aria-hidden="true" />

      <div className="relative mx-auto flex min-h-[100dvh] w-full max-w-6xl flex-col px-4 py-[var(--lg-pad-y)] sm:px-6 lg:px-8">
        <header className="flex items-center justify-between gap-3">
          <Link to="/" className="inline-flex min-h-11 items-center gap-2.5 rounded-lg focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-indigo-400">
            <img src="/wiwi-logo.png" alt="" className="h-7 w-7" aria-hidden="true" />
            <span className="text-sm font-semibold tracking-tight text-zinc-100">wiwi</span>
          </Link>
          <Link
            to="/login"
            className="inline-flex min-h-11 items-center rounded-lg px-3 text-sm font-medium text-zinc-300 transition-colors hover:text-white focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-indigo-400"
          >
            Sign in with your account
          </Link>
        </header>

        <main className="grid flex-1 items-center gap-5 py-4 lg:grid-cols-[1.02fr_0.98fr] lg:gap-12 lg:py-4">
          {/* Left: product framing + live schematic */}
          <section className="lg-slide-left hidden lg:flex lg:h-full lg:max-h-[min(720px,calc(100dvh-120px))] lg:flex-col lg:justify-center">
            <div className="max-w-xl">
              <p className="lg-eyebrow mb-4">Administrator access</p>
              <h1
                className="font-semibold tracking-[-0.03em] text-zinc-50"
                style={{ fontSize: "clamp(30px,3.3vw,46px)", lineHeight: 1.08 }}
              >
                The master key unlocks
                <span className="bg-gradient-to-r from-indigo-200 via-white to-violet-200 bg-clip-text text-transparent"> the whole gateway.</span>
              </h1>
              <p className="mt-4 max-w-lg text-[15px] leading-relaxed text-zinc-400">
                Reserved for operators who manage providers, routing, and every account on this gateway.
              </p>
              <ul className="mt-7 space-y-3" aria-label="Highlights">
                {SIGNALS.map((item) => (
                  <li key={item} className="flex items-center gap-3 text-sm text-zinc-300">
                    <CheckCircle2 className="h-4 w-4 shrink-0 text-indigo-300/90" aria-hidden="true" />
                    <span>{item}</span>
                  </li>
                ))}
              </ul>
            </div>

            <div className="relative mt-8 flex min-h-0 flex-1 items-stretch" style={{ maxHeight: "min(360px, 40vh)" }}>
              <div ref={showcaseRef} className="relative h-full w-full" style={{ height: "100%" }}>
                <div className="lg-beam-grid pointer-events-none absolute inset-0 opacity-40" aria-hidden="true" />
                <div className="pointer-events-none absolute left-1/2 top-1/2 -translate-x-1/2 -translate-y-1/2" aria-hidden="true">
                  <div className="lg-bloom h-40 w-40 rounded-full blur-3xl" />
                </div>

                <div className="absolute inset-x-0 top-0 flex items-start justify-between px-1 sm:px-4">
                  {node(0)}
                  {node(1)}
                </div>
                <div className="absolute inset-x-0 bottom-0 flex items-end justify-between px-1 sm:px-4">
                  {node(2)}
                  {node(3)}
                </div>

                <div
                  ref={hubRef}
                  className="absolute left-1/2 top-1/2 z-10 flex -translate-x-1/2 -translate-y-1/2 flex-col items-center gap-1.5"
                >
                  <div
                    className="lg-hub-ring pointer-events-none absolute rounded-full border border-indigo-400/40"
                    style={{ width: "calc(var(--lg-hub) + 16px)", height: "calc(var(--lg-hub) + 16px)" }}
                    aria-hidden="true"
                  />
                  <div
                    className="relative flex items-center justify-center rounded-full border border-white/[0.14] bg-[#0b0b0f] shadow-[0_0_0_1px_rgba(255,255,255,0.04),0_20px_60px_-20px_rgba(99,102,241,0.6)]"
                    style={{ width: "var(--lg-hub)", height: "var(--lg-hub)" }}
                  >
                    <img src="/wiwi-logo.png" alt="wiwi" className="h-7 w-7 sm:h-8 sm:w-8" />
                  </div>
                  <span className="text-[10px] font-semibold uppercase tracking-[0.2em] text-zinc-300">wiwi</span>
                </div>

                {PROVIDERS.map((prov, i) => (
                  <AnimatedBeam
                    key={prov.label}
                    containerRef={showcaseRef}
                    fromRef={nodeRefs[i]}
                    toRef={hubRef}
                    curvature={i < 2 ? 28 : -28}
                    gradientStart={prov.from}
                    gradientStop={prov.to}
                    pathColor="rgba(255,255,255,0.12)"
                    pathWidth={1.5}
                    pathOpacity={0.35}
                  />
                ))}
              </div>
            </div>
          </section>

          {/* Right: admin sign-in */}
          <section className="lg-rise flex items-center justify-center lg:justify-end">
            <h1 className="sr-only">Admin sign-in to wiwi</h1>
            <div className="w-full max-w-[440px]">
              <div className="lg-login-card overflow-hidden rounded-[20px] border">
                {/* Card header */}
                <div className="lg-card-head border-b border-white/[0.06] px-5 py-4 sm:px-8 sm:py-5">
                  <div className="flex items-start gap-4">
                    <div className="lg-login-mark" aria-hidden="true">
                      <ShieldCheck className="h-5 w-5" strokeWidth={1.75} />
                    </div>
                    <div className="min-w-0 pt-0.5">
                      <p className="lg-eyebrow">Console access</p>
                      <h2 id="al-title" className="mt-1 text-xl font-semibold tracking-tight text-zinc-50 sm:text-[1.35rem]">
                        Admin sign-in
                      </h2>
                      <p className="mt-1 text-sm text-zinc-400">Authenticate with the gateway master key.</p>
                    </div>
                  </div>
                </div>

                <form
                  className="lg-card-body p-5 sm:p-8"
                  onSubmit={submit}
                  aria-labelledby="al-title"
                  noValidate
                >
                  <div className="space-y-1.5">
                    <label htmlFor="al-key" className="block text-[13px] font-medium text-zinc-300">Master key</label>
                    <div className="group relative">
                      <ShieldCheck className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-zinc-500 transition-colors group-focus-within:text-zinc-300" aria-hidden="true" />
                      <input
                        id="al-key"
                        ref={keyRef}
                        className="admin-input h-12 w-full pl-10 pr-12 font-mono text-[13px]"
                        type={showKey ? "text" : "password"}
                        autoComplete="off"
                        spellCheck={false}
                        value={key}
                        onChange={(e) => { setKey(e.target.value); setError(null); }}
                        onKeyDown={handleCapsLock}
                        onKeyUp={handleCapsLock}
                        placeholder="sk-…"
                        required
                        disabled={busy}
                        autoCapitalize="none"
                      />
                      <button
                        type="button"
                        onClick={() => setShowKey((s) => !s)}
                        disabled={busy}
                        className="absolute right-1.5 top-1/2 inline-flex h-11 w-11 -translate-y-1/2 items-center justify-center rounded-md text-zinc-500 transition-colors hover:bg-white/[0.05] hover:text-zinc-200 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-indigo-400 disabled:opacity-50"
                        aria-label={showKey ? "Hide master key" : "Show master key"}
                        aria-pressed={showKey}
                      >
                        {showKey ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
                      </button>
                    </div>
                    {capsLock && (
                      <p className="lg-caps-warning" role="status">
                        <TriangleAlert className="h-3.5 w-3.5" aria-hidden="true" />
                        Caps Lock is on
                      </p>
                    )}
                    <p className="pt-1 text-xs leading-relaxed text-zinc-500">
                      Full administrative access. Use a personal account for day-to-day work.
                    </p>
                  </div>

                  {error && (
                    <div
                      className="mt-4 flex items-start gap-2.5 rounded-xl border border-red-500/25 bg-red-500/[0.08] px-3.5 py-3 text-sm text-red-200"
                      role="alert"
                    >
                      <TriangleAlert className="mt-0.5 h-4 w-4 shrink-0 text-red-300" aria-hidden="true" />
                      <span>{error}</span>
                    </div>
                  )}

                  <button
                    type="submit"
                    disabled={busy}
                    aria-busy={busy}
                    className="group mt-5 inline-flex h-12 w-full items-center justify-center gap-2 rounded-xl px-4 text-sm font-semibold transition-all focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-indigo-400 focus-visible:ring-offset-2 focus-visible:ring-offset-[#0b0b0d] disabled:cursor-not-allowed disabled:opacity-70"
                  >
                    {busy ? (
                      <><Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" /> Signing in…</>
                    ) : (
                      <>
                        Sign in with master key
                        <ArrowRight className="h-4 w-4 transition-transform group-hover:translate-x-0.5" aria-hidden="true" />
                      </>
                    )}
                  </button>

                  <p className="lg-card-alt mt-5 border-t border-white/[0.06] pt-3 text-center text-[13px] text-zinc-400">
                    Not an administrator?{" "}
                    <Link
                      to="/login"
                      className="inline-flex min-h-11 items-center font-medium text-zinc-200 underline decoration-zinc-600 underline-offset-4 transition-colors hover:text-white focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-indigo-400"
                    >
                      Sign in with your account
                    </Link>
                  </p>
                </form>

                <div className="lg-card-footer border-t border-white/[0.06] bg-white/[0.015] px-5 py-3 sm:px-8 sm:py-4">
                  <div className="flex items-center justify-center gap-2 text-xs text-zinc-500">
                    <ShieldCheck className="h-3.5 w-3.5 shrink-0 text-zinc-400" aria-hidden="true" />
                    <span>The master key stays in this browser to authorize admin requests.</span>
                  </div>
                </div>
              </div>
            </div>
          </section>
        </main>

        <footer className="mt-auto flex flex-row items-center justify-between gap-2 border-t border-white/[0.05] pt-3 text-xs text-zinc-500">
          <p>© {new Date().getFullYear()} wiwi</p>
          <div className="flex items-center gap-2 sm:gap-4">
            <Link to="/docs" className="inline-flex min-h-11 items-center rounded-md px-2 transition-colors hover:text-zinc-200 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-indigo-400">Documentation</Link>
            <Link to="/contact" className="inline-flex min-h-11 items-center rounded-md px-2 transition-colors hover:text-zinc-200 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-indigo-400">Support</Link>
          </div>
        </footer>
      </div>
    </div>
  );
}

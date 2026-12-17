// Shared visual primitives for the /guides section (index + detail): the
// client logo mark, the copy affordances, and the before/after "swap" diff
// strip that carries the section's one motif — a single base-URL change.

import { useEffect, useState } from "react";
import { Check, Copy } from "lucide-react";
import { MONO } from "@/lib/code-highlight";

// ── logo mark ──────────────────────────────────────────────────────────────

export function GuideLogo(props: { guide: { logo: string }; className?: string }) {
  return (
    <span
      className={`flex shrink-0 items-center justify-center rounded-lg bg-white/95 p-1 ${props.className ?? "size-8"}`}
      aria-hidden
    >
      <img src={props.guide.logo} alt="" loading="lazy" className="size-full object-contain" />
    </span>
  );
}

// ── copy affordances ────────────────────────────────────────────────────────

export function CopyButton(props: { text: string; label?: string }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const t = window.setTimeout(() => setCopied(false), 1400);
    return () => window.clearTimeout(t);
  }, [copied]);
  return (
    <button
      type="button"
      onClick={() => void navigator.clipboard?.writeText(props.text).then(() => setCopied(true))}
      className="inline-flex h-11 items-center gap-1.5 rounded-full border border-white/15 px-4 text-[13px] font-medium text-[var(--admin-text)] transition-colors hover:border-white/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/40"
    >
      {copied ? <Check size={13} className="text-emerald-300" /> : <Copy size={13} aria-hidden />}
      {copied ? "Copied" : (props.label ?? "Copy")}
    </button>
  );
}

/** Compact icon copy for a framed strip — mirrors DetailCodeBlock's copy
 *  button (44px on touch, 32px with hover on pointer devices). */
function SwapCopy(props: { text: string }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const t = window.setTimeout(() => setCopied(false), 1500);
    return () => window.clearTimeout(t);
  }, [copied]);
  return (
    <button
      type="button"
      onClick={() => void navigator.clipboard?.writeText(props.text).then(() => setCopied(true))}
      aria-label="Copy"
      className="flex h-11 w-11 shrink-0 items-center justify-center rounded-md text-[var(--admin-text-dim)] transition-colors hover:text-[var(--admin-text)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50 pointer-fine:h-8 pointer-fine:w-8"
    >
      {copied ? <Check size={14} className="text-emerald-300" /> : <Copy size={14} aria-hidden />}
    </button>
  );
}

// ── the swap diff ─────────────────────────────────────────────────────────

/** The − old / + new base-URL diff. `bare` drops the frame for use inside
 *  the inspector terminal; the framed variant carries an optional label, an
 *  optional copy button, and an optional blinking caret. */
export function SwapDiff(props: {
  before: string;
  after: string;
  bare?: boolean;
  label?: string;
  copy?: boolean;
  caret?: boolean;
  className?: string;
}) {
  const beforeEl = (
    <span className="line-through decoration-rose-400/40">{props.before}</span>
  );
  const afterEl = (
    <>
      {props.after}
      {props.caret && (
        <span className="guides-caret ml-0.5 text-emerald-300" aria-hidden>▊</span>
      )}
    </>
  );

  if (props.bare) {
    return (
      <pre className="m-0 overflow-x-auto font-mono text-[12px] leading-6" style={{ fontFamily: MONO }}>
        <div className="px-4 text-rose-300/70">
          <span className="mr-3 select-none" aria-hidden>−</span>
          {beforeEl}
        </div>
        <div className="bg-emerald-500/[0.07] px-4 text-emerald-200">
          <span className="mr-3 select-none text-emerald-400" aria-hidden>+</span>
          {afterEl}
        </div>
      </pre>
    );
  }

  return (
    <div className={`overflow-hidden rounded-xl border border-white/[0.08] bg-[#050607] ${props.className ?? ""}`}>
      {(props.label || props.copy) && (
        <div className="flex items-center justify-between gap-2 border-b border-white/[0.06] px-2 py-1.5 sm:px-4">
          <span className="font-mono text-[11px] text-[var(--admin-text-dim)]" style={{ fontFamily: MONO }}>
            {props.label}
          </span>
          {props.copy ? <SwapCopy text={props.after} /> : <span />}
        </div>
      )}
      <pre
        className="m-0 overflow-x-auto px-4 py-3.5 font-mono text-[12.5px] leading-7"
        style={{ fontFamily: MONO }}
        tabIndex={0}
      >
        <div className="text-rose-300/70">
          <span className="mr-3 select-none" aria-hidden>−</span>
          {beforeEl}
        </div>
        <div className="text-emerald-200">
          <span className="mr-3 select-none text-emerald-400" aria-hidden>+</span>
          {afterEl}
        </div>
      </pre>
    </div>
  );
}

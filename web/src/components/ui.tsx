// Shared UI kit — cloned from the Dra admin design system: admin-card
// surfaces, hairline borders, uppercase micro-labels, mono tabular values.

import { cloneElement, isValidElement, useEffect, useId, useRef, useState } from "react";
import type {
  AnchorHTMLAttributes,
  ButtonHTMLAttributes,
  ComponentProps,
  InputHTMLAttributes,
  KeyboardEvent as ReactKeyboardEvent,
  ReactNode,
  Ref,
} from "react";
import { createPortal } from "react-dom";
import {
  AlertTriangle,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Copy,
  Info,
  X,
  XCircle,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import { AnimatedNumber } from "@/components/AnimatedNumber";
import { trackSpotlight } from "@/lib/spotlight";
import type { Delta } from "@/lib/dashboard-metrics";

// -- layout ------------------------------------------------------------------

export function Card(props: {
  children: ReactNode;
  className?: string;
  /** Set false for an inner scroll container: a chart hover popout would
   *  otherwise be clipped by the card's own `overflow: hidden`. */
  clip?: boolean;
  /** Disable the pointer-tracked highlight for flat/structural cards. */
  spotlight?: boolean;
}) {
  const spotlight = props.spotlight !== false;
  return (
    <div
      onPointerMove={spotlight ? trackSpotlight : undefined}
      className={`admin-card ${props.clip === false ? "admin-card-clip-x" : ""} ${props.className ?? ""}`}
    >
      {spotlight && <span aria-hidden className="admin-card-spot" />}
      {props.children}
    </div>
  );
}

export function CardHeader(props: {
  title: ReactNode;
  subtitle?: ReactNode;
  right?: ReactNode;
  /** Optional accent glyph before the title — one visual anchor per card. */
  icon?: LucideIcon;
  className?: string;
}) {
  const Icon = props.icon;
  return (
    <div
      className={`flex flex-wrap items-center justify-between gap-x-2 gap-y-2 border-b border-[var(--admin-border)] px-5 py-3.5 ${props.className ?? ""}`}
    >
      <div className="flex min-w-0 items-center gap-2.5">
        {Icon && (
          <Icon size={14} className="shrink-0 text-[var(--admin-accent)]" aria-hidden />
        )}
        <div className="min-w-0">
          <h3 className="text-[14px] font-semibold tracking-[-0.01em] text-[var(--admin-text)]">
            {props.title}
          </h3>
          {props.subtitle && (
            <p className="mt-0.5 text-[11px] text-[var(--admin-text-muted)]">{props.subtitle}</p>
          )}
        </div>
      </div>
      {/* Wraps below the title on narrow viewports. Without it a wide set of
          controls squeezes the min-w-0 title box below its own text width and
          the title overflows into them. */}
      {props.right && <div className="flex flex-wrap items-center gap-2">{props.right}</div>}
    </div>
  );
}

export function PageHeader(props: { title: ReactNode; subtitle?: ReactNode; right?: ReactNode }) {
  return (
    <div className="mb-5 flex flex-wrap items-start justify-between gap-4">
      <div>
        <h2 className="text-2xl font-semibold tracking-[-0.02em] text-[var(--admin-text)]">
          {props.title}
        </h2>
        {props.subtitle && (
          <p className="mt-0.5 font-mono text-[13px] tracking-wide text-[var(--admin-text-muted)]">
            {props.subtitle}
          </p>
        )}
      </div>
      {/* Wraps: the header row carries up to four controls (status badge, a
          select and the export/import pair) and must not overflow a 375px
          viewport. */}
      <div className="flex flex-wrap items-center justify-end gap-2">{props.right}</div>
    </div>
  );
}

/** Quiet rule that groups a console page into scannable bands, so a grid of
 *  cards reads as sections rather than a wall. Styled under `.admin-dash`. */
export function SectionHeading(props: { label: string; hint?: string }) {
  return (
    <h3 className="admin-dash-section">
      <span>{props.label}</span>
      {props.hint && <span className="admin-dash-section-hint">{props.hint}</span>}
    </h3>
  );
}

/** One figure in a ruled summary line: a number with a quiet label under it. */
export function Figure(props: { label: string; value: string; tone?: string }) {
  return (
    <span className="flex flex-col">
      <span
        className="font-mono text-[19px] font-semibold leading-none tabular-nums tracking-[-0.02em]"
        style={{ color: props.tone ?? "var(--admin-text)" }}
      >
        {props.value}
      </span>
      <span className="mt-1.5 text-[11px] leading-none text-[var(--admin-text-dim)]">
        {props.label}
      </span>
    </span>
  );
}

// -- controls ------------------------------------------------------------------

type ButtonVariant = "primary" | "ghost" | "danger" | "outline";

const BTN: Record<ButtonVariant, string> = {
  primary: "admin-btn-primary",
  ghost: "admin-btn-ghost",
  danger: "admin-btn-danger",
  outline: "admin-btn-ghost",
};

type ButtonOwn = { variant?: ButtonVariant; className?: string };

/** A button, or — when `href` is set — an anchor styled identically.
 *
 *  The anchor form exists because `window.open()` is not a safe way to launch an
 *  external login: it is only permitted inside a user gesture, so calling it
 *  from an async callback is routinely popup-blocked, and its return value
 *  cannot report the block (`window.open(..., "noopener")` returns null on
 *  *success* in Chrome and Firefox, per spec). An `<a target="_blank">` is
 *  driven by a real click, so the browser never blocks it, and if something
 *  downstream swallows it the caller can still surface the URL for copying. */
export function Button(
  props: ButtonOwn &
    (
      | ({ href: string } & AnchorHTMLAttributes<HTMLAnchorElement>)
      | ({ href?: undefined } & ButtonHTMLAttributes<HTMLButtonElement>)
    ),
) {
  const cls = `admin-btn ${BTN[props.variant ?? "primary"]} ${props.className ?? ""}`;
  if (typeof props.href === "string") {
    const { variant: _v, className: _c, href, ...rest } = props;
    return <a href={href} className={cls} {...rest} />;
  }
  const { variant: _v, className: _c, type, ...rest } = props as ButtonOwn &
    ButtonHTMLAttributes<HTMLButtonElement> & { type?: "button" | "submit" | "reset" };
  // An unqualified <button> inside any form submits it. Every shared action
  // button is a command, not a submit; callers can still opt in with `type`.
  return <button type={type ?? "button"} className={cls} {...rest} />;
}
/** Ghost icon button: a bare lucide glyph on the shared 44px hit target.
 *  `label` is both the accessible name and the tooltip; page-specific layout
 *  (positioning, size overrides) rides `className`, appended last so it wins.
 *  `tone="danger"` swaps the hover/ring treatment for destructive actions. */
export function IconButton(
  { label, tone, className, children, ...rest }: ComponentProps<"button"> & {
    label: string;
    tone?: "default" | "danger";
  },
) {
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      className={`flex h-11 w-11 shrink-0 items-center justify-center rounded-lg text-[var(--admin-text-dim)] transition-colors focus-visible:outline-none focus-visible:ring-2 ${
        tone === "danger"
          ? "hover:bg-red-500/10 hover:text-red-400 focus-visible:ring-red-400/50"
          : "hover:bg-white/[0.04] hover:text-[var(--admin-text)] focus-visible:ring-blue-400/50"
      } ${className ?? ""}`}
      {...rest}
    >
      {children}
    </button>
  );
}

/** Text input. `ref` is accepted as a plain prop (React 19 semantics onward) so
 *  callers that need to move focus into the field — a "/" shortcut, a clear
 * button — do not have to reach for the DOM themselves. */
export function Input(props: InputHTMLAttributes<HTMLInputElement> & { ref?: Ref<HTMLInputElement> }) {
  const { className = "", ...rest } = props;
  return <input className={`admin-input ${className}`} {...rest} />;
}

/** Number input with custom dark-themed −/+ stepper buttons (native browser
 *  spinners are hidden via CSS). Optional right-aligned unit suffix. */
export function NumberInput(props: {
  value: string;
  onChange: (v: string) => void;
  min?: number;
  step?: number | "any";
  suffix?: string;
  disabled?: boolean;
  placeholder?: string;
  autoFocus?: boolean;
  className?: string;
  /** Forwarded to the inner input — Enter/Escape handling lives on callers. */
  onKeyDown?: (e: ReactKeyboardEvent<HTMLInputElement>) => void;
}) {
  const { value, onChange, min, step, suffix, disabled, onKeyDown,
          className, ...rest } = props;
  const stepN = step === "any" || step == null ? 1 : step;
  const num = value === "" ? null : Number(value);
  const atMin = min != null && num != null && !Number.isNaN(num) && num <= min;

  function clamp(n: number) {
    if (min != null && n < min) n = min;
    return n;
  }
  function bump(dir: 1 | -1) {
    const base = num == null || Number.isNaN(num) ? (min != null ? min : 0) : num;
    onChange(String(clamp(base + dir * stepN)));
  }

  return (
    <div className="admin-number-field">
      <Input
        type="number"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        onKeyDown={onKeyDown}
        min={min}
        step={step}
        disabled={disabled}
        // Merged, not overwritten: `{...rest}` used to carry the caller's
        // className back over this one, so a suffixed field lost its `pr-16`
        // and the USD/hrs label sat under the typed number (AUDIT #377).
        className={suffix ? `pr-16 ${className ?? ""}`.trim() : className}
        {...rest}
      />
      {suffix && (
        <span className="pointer-events-none absolute right-8 top-1/2 -translate-y-1/2 font-mono text-[10px] uppercase tracking-wider text-[var(--admin-text-dim)]">
          {suffix}
        </span>
      )}
      <span className="admin-number-stepper">
        <button type="button" tabIndex={-1} disabled={disabled} onClick={() => bump(1)} aria-label="Increment">
          <ChevronUp size={11} />
        </button>
        <button type="button" tabIndex={-1} disabled={disabled || atMin} onClick={() => bump(-1)} aria-label="Decrement">
          <ChevronDown size={11} />
        </button>
      </span>
    </div>
  );
}

export function Select(props: {
  value: string;
  onChange: (v: string) => void;
  options: { value: string; label: string }[];
  className?: string;
  /** Wired by Field's aria-labelledby; accepted for direct use too. */
  "aria-labelledby"?: string;
  /** Standalone selects (toolbars, filters) name themselves directly. */
  "aria-label"?: string;
}) {
  return (
    <select
      value={props.value}
      onChange={(e) => props.onChange(e.target.value)}
      aria-labelledby={props["aria-labelledby"]}
      aria-label={props["aria-label"]}
      className={`admin-input w-auto ${props.className ?? ""}`}
    >
      {props.options.map((o) => (
        <option key={o.value} value={o.value}>
          {o.label}
        </option>
      ))}
    </select>
  );
}

// Component *function* references plus the host tags Field wires directly:
// a React element's "type" is the component function for <Input/>, not the
// string "Input" — strings appear only for host elements (Backup's raw
// <input>, oauth-shared's <textarea>).
const FORM_CONTROLS: ReadonlySet<unknown> = new Set<unknown>([
  Input, Select, NumberInput, "input", "textarea",
]);

/**
 * Field labels its control with aria-labelledby wired onto the direct
 * form-control child. It must not wrap the children in a <label>: a label
 * adopts every descendant into the labelled control's accessible name, so a
 * Field holding quick-select buttons or a toggle row misnames them — the
 * general half of AUDIT #470. Callers that nest the control inside their
 * own markup (a div) name it themselves.
 */
export function Field(props: { label: string; children: ReactNode; hint?: string }) {
  const id = useId();
  // isValidElement() alone narrows children to ReactElement<unknown>, whose
  // cloneElement partial-props accept nothing; the type argument states the
  // wiring contract every Field control honors.
  const child = isValidElement<{ "aria-labelledby"?: string }>(props.children) && FORM_CONTROLS.has(props.children.type)
    ? cloneElement(props.children, { "aria-labelledby": id })
    : props.children;
  return (
    <div className="block">
      <span id={id} className="admin-label mb-1.5 block">{props.label}</span>
      {child}
      {props.hint && (
        <span className="mt-1 block text-[11px] text-[var(--admin-text-dim)]">
          {props.hint}
        </span>
      )}
    </div>
  );
}

export function Toggle(props: {
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  /** Accessible name. The switch renders no text of its own, so without this
   *  a screen reader announces an unlabelled switch (AUDIT #260). */
  label?: string;
  /** Optional id, for callers that would rather wire `aria-labelledby` to a
   *  visible label than pass a duplicate string. */
  id?: string;
  /** Extra classes, e.g. an enlarged hit area on a standalone switch. */
  className?: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={props.checked}
      aria-label={props.label}
      id={props.id}
      disabled={props.disabled}
      onClick={() => props.onChange(!props.checked)}
      className={`relative h-5 w-9 shrink-0 rounded-full transition-colors disabled:opacity-50 ${
        props.checked ? "bg-blue-500/40" : "bg-white/[0.06]"
      } ${props.className ?? ""}`}
      style={props.checked ? { boxShadow: "0 0 12px -2px rgba(59,130,246,0.3)" } : undefined}
    >
      <span
        className={`absolute top-0.5 h-4 w-4 rounded-full transition-all ${
          props.checked ? "left-[1.15rem] bg-blue-400" : "left-0.5 bg-zinc-500"
        }`}
      />
    </button>
  );
}

// -- display ------------------------------------------------------------------

const BADGE_TONES: Record<string, string> = {
  green: "admin-badge-green",
  red: "admin-badge-red",
  amber: "admin-badge-amber",
  gray: "admin-badge-gray",
  blue: "admin-badge-blue",
  violet: "admin-badge-violet",
};

export function Badge(props: { children: ReactNode; tone?: keyof typeof BADGE_TONES; title?: string }) {
  return (
    <span title={props.title} className={`admin-badge ${BADGE_TONES[props.tone ?? "gray"]}`}>
      {props.children}
    </span>
  );
}

export type StatTone = "default" | "brand" | "success" | "warning" | "danger";

const STAT_ACCENT: Record<StatTone, string> = {
  default: "rgba(255,255,255,0.35)",
  brand: "var(--admin-accent)",
  success: "var(--admin-success)",
  warning: "var(--admin-warning)",
  danger: "var(--admin-danger)",
};

function TileSparkline(props: { points: number[]; accent: string }) {
  const w = 104;
  const h = 32;
  const max = Math.max(1, ...props.points);
  const n = props.points.length;
  const xy = props.points.map((v, i) => [
    n <= 1 ? 0 : (i / (n - 1)) * w,
    h - 3 - (v / max) * (h - 6),
  ]);
  const line = xy.map(([x, y]) => `${x.toFixed(1)},${y.toFixed(1)}`).join(" ");
  const area = `0,${h} ${line} ${w},${h}`;
  const [lx, ly] = xy[xy.length - 1] ?? [w, h - 3];
  // useId keeps gradient ids unique when several tiles render side by side.
  const gid = `tile-spark-${useId().replace(/:/g, "")}`;
  return (
    <svg viewBox={`0 0 ${w} ${h}`} className="h-8 w-[104px] shrink-0 overflow-visible" aria-hidden>
      <defs>
        <linearGradient id={gid} x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor={props.accent} stopOpacity={0.22} />
          <stop offset="100%" stopColor={props.accent} stopOpacity={0} />
        </linearGradient>
      </defs>
      <polygon points={area} fill={`url(#${gid})`} />
      <polyline
        points={line}
        fill="none"
        stroke={props.accent}
        strokeOpacity={0.85}
        strokeWidth={1.5}
        strokeLinecap="round"
        strokeLinejoin="round"
        vectorEffect="non-scaling-stroke"
      />
      <circle cx={lx} cy={ly} r={5} fill={props.accent} opacity={0.18} />
      <circle cx={lx} cy={ly} r={2.25} fill={props.accent} />
    </svg>
  );
}

function DeltaChip(props: { delta: Delta; goodDir: "up" | "down" }) {
  if (props.delta.pct === null) {
    return <span className="admin-delta-chip admin-delta-flat">— vs prev hour</span>;
  }
  if (props.delta.dir === "flat") {
    return <span className="admin-delta-chip admin-delta-flat">±0% vs prev hour</span>;
  }
  const cls = props.delta.dir === props.goodDir ? "admin-delta-up" : "admin-delta-down";
  const arrow = props.delta.dir === "up" ? "↑" : "↓";
  return (
    <span className={`admin-delta-chip ${cls}`}>
      {arrow} {Math.abs(props.delta.pct).toFixed(0)}% vs prev hour
    </span>
  );
}

export function StatCard(props: {
  label: string;
  value: string;
  sub?: string;
  icon?: LucideIcon;
  tone?: StatTone;
  /** Hero metric: larger value + accent-tinted surface. */
  featured?: boolean;
  /** 12-point sparkline, oldest first. */
  spark?: number[];
  /** Change vs the previous hour. */
  delta?: Delta;
  /** Which direction of `delta` is good (default: down). */
  deltaGoodDir?: "up" | "down";
  /** Zero-traffic state: pulse the value instead of flat zeros. */
  waiting?: boolean;
  /**
   * Underlying numeric value. When given (together with `format`), the tile
   * counts up to it on change instead of snapping — the live-refresh cue.
   */
  numeric?: number;
  /** Formatter for `numeric`; falls back to `value`. */
  format?: (n: number) => string;
  /** Inline share bar under the sub row: 0..1 fraction, accent-colored. */
  progress?: { value: number; color?: string };
  /** Stacked multicolor mini-strip (token-kind share), rendered like
   *  `progress` but segmented; each part is a `label: value` pair and the
   *  widths are fractions of the total. */
  strip?: { label: string; value: number; color: string }[];
  /** Text shown right-aligned inside the progress/strip track row. */
  progressRight?: string;
  /** Secondary rank: a quieter rule of figures below the headline tiles.
   *  Drops the accent wash and shrinks the value — the visual dowry of a
   *  metric that supports the story rather than being it. */
  compact?: boolean;
}) {
  const accent = STAT_ACCENT[props.tone ?? "default"];
  const Icon = props.icon;
  const animated =
    props.numeric != null &&
    Number.isFinite(props.numeric) &&
    props.format != null;
  return (
    <Card
      className={`group relative ${props.compact ? "p-4" : "p-5"} ${
        props.featured ? "admin-stat-highlight" : ""
      }`}
    >
      {/* Accent wash — a corner glow that warms on hover, matching the tile's
          tone, so featured tiles read as "live surfaces" not just cards. */}
      <span
        aria-hidden
        className={`admin-stat-wash pointer-events-none absolute inset-0${props.compact ? " hidden" : ""}`}
        style={{ background: `radial-gradient(120% 90% at 100% 0%, ${accent}0F 0%, transparent 60%)` }}
      />
      <div className="admin-stat-body relative z-10" data-tone={props.tone ?? "default"} style={{ ["--stat-accent" as string]: accent }}>
        <div className={`flex items-center gap-2 ${props.compact ? "mb-2" : "mb-3"}`}>
          {Icon && (
            <span className="admin-stat-icon" aria-hidden>
              <Icon className="h-3.5 w-3.5 shrink-0" style={{ color: accent }} />
            </span>
          )}
          <span className="admin-label">{props.label}</span>
        </div>
        <div className="flex items-end justify-between gap-3">
          <p
            className={`admin-stat-value font-mono ${props.featured ? "text-[28px]" : props.compact ? "text-[18px]" : "text-[22px]"} ${
              props.waiting ? "admin-waiting-pulse" : ""
            }`}
          >
            {animated ? (
              <AnimatedNumber value={props.numeric as number} format={props.format!} />
            ) : (
              props.value
            )}
          </p>
          {props.spark && props.spark.some((v) => v > 0) && (
            <TileSparkline points={props.spark} accent={accent} />
          )}
        </div>
        {(props.sub || props.delta) && (
          <div className="mt-2 flex flex-wrap items-center gap-2">
            {props.sub && (
              <p className="font-mono text-[11px] text-[var(--admin-text-dim)]">{props.sub}</p>
            )}
            {props.delta && <DeltaChip delta={props.delta} goodDir={props.deltaGoodDir ?? "down"} />}
          </div>
        )}
        {(props.progress || props.strip) && (
          <div className="mt-3">
            {props.strip ? (
              <div className="flex h-1.5 w-full overflow-hidden rounded-full bg-white/[0.04]">
                {props.strip
                  .filter((p) => p.value > 0)
                  .map((p) => (
                    <span
                      key={p.label}
                      className="h-full transition-[width] duration-500 ease-out"
                      style={{ width: `${p.value * 100}%`, backgroundColor: p.color }}
                      title={`${p.label}: ${Math.round(p.value * 100)}%`}
                    />
                  ))}
              </div>
            ) : (
              <ProgressBar
                value={props.progress!.value}
                tone={props.progress!.color}
              />
            )}
            {props.progressRight && (
              <div className="mt-1 flex justify-end">
                <span className="font-mono text-[10px] tabular-nums text-[var(--admin-text-dim)]">
                  {props.progressRight}
                </span>
              </div>
            )}
          </div>
        )}
      </div>
    </Card>
  );
}

export function ProgressBar(props: { value: number; tone?: string }) {
  const pct = Math.min(100, Math.max(0, props.value * 100));
  return (
    <div className="h-1.5 w-full overflow-hidden rounded-full bg-white/[0.05]">
      <div
        className={`h-full rounded-full transition-[width] duration-500 ease-out motion-reduce:transition-none ${props.tone ?? (pct >= 100 ? "bg-red-400" : pct >= 80 ? "bg-amber-400" : "bg-emerald-400")}`}
        style={{ width: `${pct}%` }}
      />
    </div>
  );
}

export function Spinner(props: { className?: string }) {
  return (
    <div className={`relative h-8 w-8 ${props.className ?? ""}`}>
      <div className="absolute inset-0 rounded-full border border-white/[0.04]" />
      <div className="absolute inset-0 animate-spin rounded-full border-2 border-transparent border-t-blue-400/50 motion-reduce:animate-none" />
    </div>
  );
}

/** Loading placeholder over the shared `.admin-skeleton` shimmer. Decorative
 *  by construction: a page announces loading through its own `aria-busy`
 *  region, so the bars themselves stay out of the accessibility tree. */
export function Skeleton(props: { className?: string }) {
  return <div aria-hidden className={`admin-skeleton ${props.className ?? ""}`} />;
}

/** Live-updating indicator pill: pulsing dot + "live" label when connected. */
export function LiveBadge(props: { connected: boolean }) {
  return (
    <span className="admin-live-badge">
      <span className={props.connected ? "admin-pulse-dot" : "h-1.5 w-1.5 rounded-full bg-zinc-600"} />
      {props.connected ? "live" : "offline"}
    </span>
  );
}

export function EmptyState(props: {
  children?: ReactNode;
  icon?: LucideIcon;
  title?: ReactNode;
  /** Primary action. An empty state that names a button in its prose is asking
   *  the reader to find it; offering the button is what closes the loop. */
  action?: ReactNode;
}) {
  const Icon = props.icon;
  return (
    <div className="flex flex-col items-center gap-3 px-4 py-12 text-center">
      {Icon && (
        <span className="flex h-10 w-10 items-center justify-center rounded-xl border border-[var(--admin-border)] bg-white/[0.03]">
          <Icon size={17} className="text-[var(--admin-text-dim)]" />
        </span>
      )}
      {props.title && (
        <div className="text-[14px] font-medium text-[var(--admin-text)]">{props.title}</div>
      )}
      {props.children && (
        <p className="max-w-md text-[13px] leading-relaxed text-[var(--admin-text-dim)]">
          {props.children}
        </p>
      )}
      {props.action}
    </div>
  );
}

export function ErrorText(props: { children: ReactNode }) {
  return (
    <p
      role="alert"
      className="rounded-[10px] border border-red-500/10 bg-red-500/[0.04] px-2.5 py-2 text-[12px] text-red-400"
    >
      {props.children}
    </p>
  );
}

// -- alert ---------------------------------------------------------------------

export type AlertTone = "info" | "success" | "warning" | "danger";

const ALERT_TONES: Record<AlertTone, { cls: string; Icon: LucideIcon }> = {
  info: { cls: "admin-alert-info", Icon: Info },
  success: { cls: "admin-alert-success", Icon: CheckCircle2 },
  warning: { cls: "admin-alert-warning", Icon: AlertTriangle },
  danger: { cls: "admin-alert-danger", Icon: XCircle },
};

/** Block-level status notice.
 *
 *  Replaces the hand-rolled `rounded-lg border border-emerald-500/20
 *  bg-emerald-500/[0.04]` divs that had accumulated across the console. Those
 *  hardcoded palette values bypassed the `--admin-*` tokens entirely, so they
 *  drifted from every other surface, and none of them could be dismissed.
 *  `onDismiss` makes that structurally impossible going forward. */
export function Alert(props: {
  tone?: AlertTone;
  /** Override the tone's default icon; pass `null` for a text-only notice. */
  icon?: LucideIcon | null;
  title?: ReactNode;
  onDismiss?: () => void;
  children?: ReactNode;
  action?: ReactNode;
  className?: string;
}) {
  const tone = ALERT_TONES[props.tone ?? "info"];
  const Icon = props.icon === null ? null : (props.icon ?? tone.Icon);
  return (
    <div
      // `danger` interrupts; everything else reports politely. A page that
      // renders four notices should not have all four announced at once.
      role={props.tone === "danger" ? "alert" : "status"}
      className={`admin-alert ${tone.cls} ${props.className ?? ""}`}
    >
      {Icon && <Icon size={15} className="mt-px shrink-0" aria-hidden />}
      <div className="min-w-0 flex-1">
        {props.title && <div className="text-[13px] font-medium">{props.title}</div>}
        {props.children && (
          <div className={`text-[12px] leading-relaxed ${props.title ? "mt-0.5" : ""}`}>
            {props.children}
          </div>
        )}
        {props.action && <div className="mt-2.5 flex flex-wrap items-center gap-2">{props.action}</div>}
      </div>
      {props.onDismiss && (
        // 44px hit area per the binding tap-target rule; the negative margin
        // keeps the optical size of the X close to the notice's edge.
        <IconButton label="Dismiss" onClick={props.onDismiss} className="-mr-2 -mt-2">
          <X size={14} aria-hidden />
        </IconButton>
      )}
    </div>
  );
}

// -- table --------------------------------------------------------------------

export function Table(props: {
  head: ReactNode[];
  children: ReactNode;
  className?: string;
  /** Accessible name for the scrollable table region (screen readers). */
  scrollLabel?: string;
  /** `aria-sort` per column index — set it on the active sortable column only.
   *  The attribute belongs on the `<th>` (which carries the `columnheader` role),
   *  not on the button inside it, so it cannot live inside `head`. */
  headSort?: Record<number, "ascending" | "descending" | "none" | undefined>;
}) {
  return (
    <div className={`admin-table ${props.className ?? ""}`}>
      <div
        role="region"
        aria-label={props.scrollLabel ?? "Table, scrollable"}
        tabIndex={0}
        className="admin-scroll overflow-x-auto focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-400/50"
      >
        <table className="w-full text-left">
          <thead>
            <tr>
              {props.head.map((h, i) => (
                <th key={i} aria-sort={props.headSort?.[i]}>
                  {h}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>{props.children}</tbody>
        </table>
      </div>
    </div>
  );
}

export function TD(props: { children: ReactNode; className?: string; colSpan?: number }) {
  return (
    <td colSpan={props.colSpan} className={props.className ?? ""}>
      {props.children}
    </td>
  );
}

/** Clickable column header that sorts its table. `K` is the caller's own sort-key
 *  union, so each page keeps its own key vocabulary while sharing this affordance.
 *  The caller announces the active column through `Table`'s `headSort` —
 *  `aria-sort` belongs on the `<th>` (the columnheader), not on this button. */
export function SortHeader<K extends string>(props: {
  label: string;
  k: K;
  active: K;
  dir: "asc" | "desc";
  onSort: (k: K) => void;
}) {
  const isActive = props.k === props.active;
  return (
    <button
      type="button"
      className="inline-flex items-center gap-1 transition-colors hover:text-[var(--admin-text)] focus-visible:text-[var(--admin-text)]"
      onClick={() => props.onSort(props.k)}
    >
      {props.label}
      <span aria-hidden className={isActive ? "text-blue-400" : "opacity-30"}>
        {isActive && props.dir === "asc" ? "▲" : "▼"}
      </span>
    </button>
  );
}

// -- dialog ---------------------------------------------------------------------

/** Where overlays (dialog, drawer) are portalled to.
 *
 *  Not `document.body`: the admin design tokens (`--admin-surface-elevated`,
 *  `--admin-text`, `--admin-border`, …) are declared on the `[data-admin]`
 *  wrapper so the public marketing pages never inherit them. A portal into
 *  `body` sits *outside* that wrapper, so every `var(--admin-*)` inside an
 *  overlay resolved to nothing — the drawer panel came out with no background
 *  at all and the log table behind it showed straight through it. Portalling
 *  into the admin root keeps the tokens in scope while still escaping the
 *  page's own `overflow`/`transform` containers. */
function overlayHost(): Element {
  return document.querySelector("[data-admin]") ?? document.body;
}

export function Dialog(props: {
  open: boolean;
  title: ReactNode;
  onClose: () => void;
  children: ReactNode;
  wide?: boolean;
  /** Max-width for the panel. Defaults to the `wide`-derived size, so omitting
   *  it (or passing `wide`) keeps the previous behaviour. */
  size?: "md" | "3xl" | "5xl";
  /** Cap the dialog to the viewport so a tall form never pushes its own action
   *  bar off-screen. This also stops the body scrolling, so a `contained` caller
   *  MUST provide its own `overflow-y-auto` region or its content will be
   *  clipped and unreachable. */
  contained?: boolean;
  /** Optional leading icon in the header (accented chip). */
  icon?: LucideIcon;
  /** Optional second line under the title. */
  subtitle?: ReactNode;
  /** Optional sticky footer row pinned below the (scrolling) body. Rendered
   *  right-aligned on desktop; full-width and stacked on mobile. */
  footer?: ReactNode;
  /** Hide the default bottom hairline divider on the footer. */
  footerBordered?: boolean;
  /** Frosted-glass treatment: blurred translucent panel over a softly dimmed,
   *  blurred backdrop. Opt-in so every other dialog keeps its solid surface. */
  glass?: boolean;
}) {
  const panelRef = useRef<HTMLDivElement | null>(null);
  // `onClose` is read through a ref so the focus effect below can depend on
  // `open` alone. With `props` in the dep array the effect re-ran on EVERY
  // parent render — and its cleanup re-called `restoreTo.focus()`, so any
  // background refetch (these pages poll every 15s) yanked focus out of
  // whatever field the user was typing in, and could also capture `restoreTo`
  // as the panel itself.
  const onCloseRef = useRef(props.onClose);
  useEffect(() => {
    onCloseRef.current = props.onClose;
  });
  useEffect(() => {
    if (!props.open) return;
    // Remember the trigger so focus returns to it when the dialog closes — a
    // keyboard user who opens a modal should land back where they started, not
    // at the top of the document (A11y). Captured on open, before the move.
    const restoreTo = document.activeElement as HTMLElement | null;
    const panel = panelRef.current;
    const FOCUSABLE =
      'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';
    // Move focus into the dialog on open (prefers the first field), so Tab
    // starts inside the panel rather than on the page behind it.
    const initial = panel?.querySelector<HTMLElement>(FOCUSABLE) ?? panel;
    initial?.focus?.();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        onCloseRef.current();
        return;
      }
      // Focus trap: with an open modal, Tab must cycle within the panel and
      // never reach the page behind it. Wrap from the last node to the first
      // (and Shift-Tab the other way). Without this, keyboard focus escapes the
      // dialog into the inert content underneath.
      if (e.key !== "Tab" || panel == null) return;
      const nodes = Array.from(panel.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
        (n) => n.offsetParent !== null || n === document.activeElement,
      );
      if (nodes.length === 0) return;
      const first = nodes[0];
      const last = nodes[nodes.length - 1];
      const active = document.activeElement as HTMLElement | null;
      if (e.shiftKey && (active === first || !panel.contains(active))) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && (active === last || !panel.contains(active))) {
        e.preventDefault();
        first.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      restoreTo?.focus?.();
    };
  }, [props.open]);

  if (!props.open) return null;
  const sizeClass = props.size ?? (props.wide ? "3xl" : "md");
  const SIZE_CLASS: Record<NonNullable<typeof props.size>, string> = {
    md: "max-w-md",
    "3xl": "max-w-3xl",
    "5xl": "max-w-5xl",
  };
  const Icon = props.icon;
  return createPortal(
    <div
      className={`admin-overlay-enter fixed inset-0 z-50 flex items-start justify-center overflow-y-auto ${
        props.glass ? "admin-glass-overlay" : "bg-black/70"
      } ${
        props.contained ? "p-3 pt-[6vh] sm:p-4 sm:pt-[8vh]" : "p-4 pt-[10vh]"
      }`}
      onClick={(e) => {
        if (e.target === e.currentTarget) props.onClose();
      }}
    >
      <div
        ref={panelRef}
        role="dialog"
        aria-modal="true"
        tabIndex={-1}
        className={`admin-dialog-enter w-full overflow-hidden rounded-2xl ${
          props.glass
            ? "admin-glass-panel"
            : "border border-white/[0.06] bg-[var(--admin-surface-elevated)] shadow-2xl shadow-black/60"
        } ${SIZE_CLASS[sizeClass]} ${
          props.contained ? "flex max-h-[88vh] flex-col" : ""
        }`}
      >
        <div className="flex items-start justify-between gap-4 border-b border-white/[0.06] px-5 py-4">
          <div className="flex min-w-0 items-start gap-3">
            {Icon && (
              <span className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-white/[0.08]">
                <Icon className="h-4 w-4 text-[var(--admin-text)]" />
              </span>
            )}
            <div className="min-w-0">
              <h3 className="text-[14px] font-semibold leading-tight text-[var(--admin-text)]">
                {props.title}
              </h3>
              {props.subtitle && (
                <p className="mt-1 text-[12px] leading-snug text-[var(--admin-text-muted)]">
                  {props.subtitle}
                </p>
              )}
            </div>
          </div>
          <IconButton label="Close" onClick={props.onClose} className="-mr-2">
            <X size={16} />
          </IconButton>
        </div>
        {/* A contained body deliberately does not scroll: the panel is capped to
            the viewport, so the consumer owns the single scroll region. A nested
            scroll here is what makes a tall form feel cramped on short screens. */}
        <div
          className={
            props.contained
              ? `flex min-h-0 flex-1 flex-col overflow-hidden p-5 ${props.footer ? "pb-4" : ""}`
              : props.footer
                ? "p-5 pb-4"
                : "p-5"
          }
        >
          {props.children}
        </div>
        {props.footer && (
          <div
            className={
              props.footerBordered === false
                ? "flex flex-col-reverse gap-2.5 px-5 py-4 sm:flex-row sm:items-center sm:justify-end"
                : `flex flex-col-reverse gap-2.5 border-t px-5 py-4 sm:flex-row sm:items-center sm:justify-end ${
                    props.glass ? "border-white/[0.08] bg-white/[0.02]" : "border-white/[0.06] bg-[#0c0c0c]"
                  }`
            }
          >
            {props.footer}
          </div>
        )}
      </div>
    </div>,
    overlayHost(),
  );
}

// -- drawer (side-specific slide-in panel) -----------------------------------

export function Drawer(props: {
  open: boolean;
  onClose: () => void;
  children: ReactNode;
  /** Pixel width of the panel (default 560). */
  width?: number;
  /** Surface-specific layout classes; behavior stays shared. */
  className?: string;
  /** Navigation/history drawers enter from the leading edge. */
  side?: "left" | "right";
  /** ID of the visible heading that names the dialog. */
  ariaLabelledBy?: string;
}) {
  const { open, onClose, children, width, className, side = "right", ariaLabelledBy } = props;
  const panelRef = useRef<HTMLDivElement | null>(null);
  const closeRef = useRef(onClose);
  useEffect(() => {
    closeRef.current = onClose;
  });
  useEffect(() => {
    if (!open) return;
    const panel = panelRef.current;
    const restoreTo = document.activeElement as HTMLElement | null;
    const selector =
      'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';
    (panel?.querySelector<HTMLElement>(selector) ?? panel)?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        closeRef.current();
        return;
      }
      if (e.key !== "Tab" || !panel) return;
      const nodes = Array.from(panel.querySelectorAll<HTMLElement>(selector)).filter(
        (node) => node.offsetParent !== null || node === document.activeElement,
      );
      const first = nodes[0];
      const last = nodes[nodes.length - 1];
      if (!first || !last) return;
      if (e.shiftKey && (document.activeElement === first || !panel.contains(document.activeElement))) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && (document.activeElement === last || !panel.contains(document.activeElement))) {
        e.preventDefault();
        first.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      restoreTo?.focus();
    };
  }, [open]);
  if (!open) return null;
  return createPortal(
    <div className="admin-overlay-enter fixed inset-0 z-50 overflow-hidden">
      <div className="absolute inset-0 bg-black/60 backdrop-blur-[2px]" onClick={onClose} aria-hidden />
      <div
        ref={panelRef}
        role="dialog"
        aria-modal="true"
        aria-label={ariaLabelledBy ? undefined : "Details"}
        aria-labelledby={ariaLabelledBy}
        tabIndex={-1}
        className={`${side === "left" ? "admin-drawer-enter-left left-0 border-r" : "admin-drawer-enter right-0 border-l"} absolute top-0 flex h-dvh flex-col border-white/[0.06] bg-[var(--admin-surface-elevated)] shadow-2xl shadow-black/60 ${className ?? ""}`}
        style={{ width: `min(${width ?? 560}px, 100vw)` }}
      >
        {children}
      </div>
    </div>,
    overlayHost(),
  );
}


export function CopyButton(props: { text: string; className?: string }) {
  const [copied, setCopied] = useState(false);
  const [failed, setFailed] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => {
    if (timer.current) clearTimeout(timer.current);
  }, []);
  return (
    <Button
      variant="outline"
      className={props.className}
      onClick={async () => {
        try {
          await navigator.clipboard.writeText(props.text);
          setFailed(false);
          setCopied(true);
        } catch {
          // Clipboard access can be denied (insecure context, permissions).
          // Saying "Copied" when nothing was copied is worse than saying so.
          setCopied(false);
          setFailed(true);
        }
        timer.current = setTimeout(() => {
          setCopied(false);
          setFailed(false);
        }, 1500);
      }}
    >
      {copied ? (
        <Check size={14} aria-hidden />
      ) : failed ? (
        <AlertTriangle size={14} aria-hidden />
      ) : (
        <Copy size={14} aria-hidden />
      )}
      {copied ? "Copied" : failed ? "Copy failed" : "Copy"}
    </Button>
  );
}

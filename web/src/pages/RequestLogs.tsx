// Request logs — ring-backed table with client-side filters, optional SSE live
// tail, a window overview band, and a slide-in detail drawer with sectioned
// metadata + retry chain.

import { useEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import {
  Activity,
  AlertTriangle,
  ArrowLeftRight,
  Brain,
  Check,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Copy,
  DollarSign,
  Gauge,
  Hash,
  Inbox,
  Layers,
  MessageSquare,
  Repeat,
  Server,
  Timer,
  Wrench,
  X,
} from "lucide-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { getRequestLogs } from "@/api/client";
import { useAdminStream } from "@/api/stream";
import type { Attempt, RequestLogEntry } from "@/api/types";
import {
  LatencyRibbon,
  StatusMix,
  TokenRibbon,
  VisualCard,
} from "@/components/console-visuals";
import { latencyProfile, statusSlices } from "@/lib/console-stats";
import { fmtDateTime, fmtInt, fmtPct, fmtTokens, fmtUsd, mean, p95 } from "@/lib/format";
import {
  Badge,
  Button,
  Card,
  Drawer,
  EmptyState,
  ErrorText,
  IconButton,
  PageHeader,
  ProgressBar,
  Select,
} from "@/components/ui";
import {
  LiveTail,
  LogRow,
  LogsFooter,
  LogsSkeleton,
  LogsTable,
  LogTD,
  MonoCell,
  NumCell,
  SearchInput,
  StatusBadge,
  TimeAgo,
} from "./logs-shared";
import { useNow } from "@/lib/use-now";

type StatusFilter = "all" | "2xx" | "4xx" | "5xx";
type RangeFilter = "5m" | "15m" | "30m" | "1h" | "6h" | "24h" | "7d" | "all";

/** Lookback window per range. Defaults to 30 minutes — recent traffic is what
 *  this page is opened for, and a bounded default keeps the client-side filter
 *  (and the summary chips) meaningful on a busy gateway. */
const DEFAULT_RANGE: RangeFilter = "30m";

/** Rows rendered before the "show more" control appears. The window is applied
 *  client-side, so a wide range (24h+) can leave thousands of rows in view;
 *  every row is ~15 DOM nodes and the page stalls on each filter/poll without
 *  a cap. The summary chips still aggregate the whole filtered set. */
const ROWS_PER_PAGE = 250;

const RANGE_SECS: Record<Exclude<RangeFilter, "all">, number> = {
  "5m": 300,
  "15m": 900,
  "30m": 1800,
  "1h": 3600,
  "6h": 21600,
  "24h": 86400,
  "7d": 604800,
};

const RANGE_OPTIONS: { value: RangeFilter; label: string }[] = [
  { value: "5m", label: "Last 5 minutes" },
  { value: "15m", label: "Last 15 minutes" },
  { value: "30m", label: "Last 30 minutes" },
  { value: "1h", label: "Last hour" },
  { value: "6h", label: "Last 6 hours" },
  { value: "24h", label: "Last 24 hours" },
  { value: "7d", label: "Last 7 days" },
  { value: "all", label: "All time" },
];

/** Range label for prose — "Last 30 minutes" → "last 30 minutes". */
function rangeLabel(range: RangeFilter): string {
  const label = RANGE_OPTIONS.find((o) => o.value === range)?.label ?? "selected range";
  return label.charAt(0).toLowerCase() + label.slice(1);
}

const CANONICAL_SURFACES = ["chat", "messages", "responses", "embeddings"];

/** Token-mix palette — the same four colours the Usage / Analytics pages use
 *  for input / cached / reasoning / output, so one strip reads the same
 *  wherever it appears. */
const TOKEN_COLORS = ["#3b82f6", "#199e70", "#a855f7", "#c98500"] as const;

const EMPTY: RequestLogEntry[] = [];

// ---------------------------------------------------------------------------
// Column layout
// ---------------------------------------------------------------------------

/** Per-column classes, shared by the `<th>` and its `<td>`s.
 *
 *  A request row carries fifteen columns — token counts, TTFT, throughput,
 *  cache state — which is roughly 1,600px wide. At a 375px viewport that is
 *  a row the reader has to scroll sideways through to find the status code,
 *  and on a 1,440px laptop the console's 300px sidebar leaves the table
 *  narrower than the full set anyway. So each column declares the narrowest
 *  viewport it still earns its width on, and everything below that is dropped
 *  rather than hidden behind a scroll: a phone shows time, model, status and
 *  latency, a laptop adds the routing and cost columns, and a wide desktop
 *  gets the token detail. The drawer always has the full picture. */
const COL = {
  key: "hidden sm:table-cell",
  provider: "hidden md:table-cell",
  tokIn: "hidden lg:table-cell text-right",
  tokCached: "hidden 2xl:table-cell text-right",
  tokReasoning: "hidden 2xl:table-cell text-right",
  tokOut: "hidden lg:table-cell text-right",
  tps: "hidden 2xl:table-cell text-right",
  ttft: "hidden md:table-cell text-right",
  latency: "text-right",
  cost: "hidden sm:table-cell text-right",
  cache: "hidden xl:table-cell",
  open: "hidden sm:table-cell",
} as const;
const HEAD: { label: string; cls?: string }[] = [
  { label: "Time" },
  { label: "Key", cls: COL.key },
  { label: "Model" },
  { label: "Provider / key", cls: COL.provider },
  { label: "Status" },
  { label: "Tok in", cls: COL.tokIn },
  { label: "Tok cached", cls: COL.tokCached },
  { label: "Tok reasoning", cls: COL.tokReasoning },
  { label: "Tok out", cls: COL.tokOut },
  { label: "Gen TPS", cls: COL.tps },
  { label: "TTFT", cls: COL.ttft },
  { label: "Latency", cls: COL.latency },
  { label: "Cost", cls: COL.cost },
  { label: "Cache", cls: COL.cache },
  { label: "", cls: COL.open },
];

/** Left-edge accent that mirrors the status tone, so a failing request is
 *  findable from the edge of the table without reading the badge. */
function accentBar(l: RequestLogEntry): string {
  if (l.status >= 500) return "border-l-red-500/60";
  if (l.status >= 400) return "border-l-amber-500/60";
  if (l.status < 300) return "border-l-emerald-500/45";
  return "border-l-transparent";
}

function asRequestEntry(data: unknown): RequestLogEntry | null {
  if (typeof data !== "object" || data === null) return null;
  const d = data as Record<string, unknown>;
  return typeof d.request_id === "string" && typeof d.ts === "number"
    ? (data as RequestLogEntry)
    : null;
}

function statusIn(status: number, filter: StatusFilter): boolean {
  if (filter === "2xx") return status >= 200 && status < 300;
  if (filter === "4xx") return status >= 400 && status < 500;
  if (filter === "5xx") return status >= 500;
  return true;
}

/** Human-readable latency: seconds at 1s+, milliseconds below. */
function fmtLatency(ms: number): string {
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${Math.round(ms)}ms`;
}

/** Distinct values in stable order; `preferred` pins canonical entries first. */
function distinctOptions(
  logs: RequestLogEntry[],
  keyOf: (l: RequestLogEntry) => string,
  allLabel: string,
  preferred?: string[],
): { value: string; label: string }[] {
  const present = new Set<string>();
  for (const l of logs) {
    const v = keyOf(l);
    if (v) present.add(v);
  }
  const ordered = preferred
    ? [
        ...preferred.filter((v) => present.has(v)),
        ...[...present].filter((v) => !preferred.includes(v)).sort(),
      ]
    : [...present].sort();
  return [{ value: "all", label: allLabel }, ...ordered.map((v) => ({ value: v, label: v }))];
}

// ---------------------------------------------------------------------------
// Overview band
// ---------------------------------------------------------------------------

/** Segmented pill control — the status and range filters are flipped between
 *  constantly, so they read as one-click options rather than dropdown menus.
 *  Full labels in `title` tooltips; the pills themselves stay short. */
function SegmentControl(props: {
  value: string;
  options: { value: string; label: string; title?: string; disabled?: boolean }[];
  onChange: (v: string) => void;
  ariaLabel: string;
}) {
  return (
    <div className="admin-segment" role="group" aria-label={props.ariaLabel}>
      {props.options.map((o) => (
        <button
          key={o.value}
          type="button"
          aria-pressed={props.value === o.value}
          disabled={o.disabled}
          title={o.title ?? o.label}
          onClick={() => props.onChange(o.value)}
          className="admin-segment-btn"
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

interface WindowStats {
  total: number;
  errors: number;
  errorRate: number;
  latencies: number[];
  maxLatency: number;
  avgLatency: number;
  p95Latency: number;
  avgTps: number;
  streamed: number;
  tokIn: number;
  tokCached: number;
  tokReasoning: number;
  tokOut: number;
  cost: number;
  savings: number;
  /** HTTP statuses in the window, for the response-class split. */
  statuses: number[];
}

/** Six headline numbers for the filtered window, plus the response-class split.
 *
 *  A reader who opens this page is usually asking "is it healthy?" before
 *  "show me the rows" — the band answers that without scrolling to the
 *  dashboard, and it aggregates the same filtered set the table shows, so the
 *  chips and the rows can never disagree. */
function WindowOverview(props: {
  stats: WindowStats;
  range: RangeFilter;
  insightsOpen: boolean;
  onToggleInsights: () => void;
}) {
  const s = props.stats;
  const errTone =
    s.errorRate === 0 ? "var(--admin-success)" : s.errorRate < 0.05 ? "var(--admin-warning)" : "var(--admin-danger)";

  const tiles: {
    label: string;
    value: string;
    sub?: string;
    icon: typeof Activity;
    tone: string;
  }[] = [
    {
      label: "requests",
      value: fmtInt(s.total),
      sub: `${fmtInt(s.streamed)} streaming`,
      icon: Activity,
      tone: "var(--admin-accent)",
    },
    {
      label: "error rate",
      value: fmtPct(s.errorRate),
      sub: `${fmtInt(s.errors)} failed`,
      icon: AlertTriangle,
      tone: errTone,
    },
    {
      label: "p95 latency",
      value: s.p95Latency > 0 ? fmtLatency(s.p95Latency) : "—",
      sub: `avg ${fmtLatency(s.avgLatency)}`,
      icon: Timer,
      tone: "var(--admin-accent-purple)",
    },
    {
      label: "throughput",
      value: s.avgTps > 0 ? s.avgTps.toFixed(1) : "—",
      sub: "tok/s avg",
      icon: Gauge,
      tone: "var(--admin-accent-purple)",
    },
    {
      label: "tokens",
      value: fmtTokens(s.tokIn + s.tokOut),
      sub: `${fmtTokens(s.tokIn)} in · ${fmtTokens(s.tokOut)} out`,
      icon: Layers,
      tone: "var(--admin-accent)",
    },
    {
      label: "spend",
      value: fmtUsd(s.cost),
      sub: s.savings > 0 ? `saved ${fmtUsd(s.savings)}` : "no cache savings",
      icon: DollarSign,
      tone: "var(--admin-success)",
    },
  ];

  return (
    <Card className="mb-3">
      {/* `gap-px` over a border-coloured plane draws the hairlines between the
          cells, so the band reads as one instrument panel rather than six
          floating cards. */}
      <div className="grid gap-px bg-[var(--admin-border)] lg:grid-cols-[minmax(0,1fr)_248px]">
        <div className="grid grid-cols-2 gap-px bg-[var(--admin-border)] sm:grid-cols-3 2xl:grid-cols-6">
          {tiles.map((t) => {
            const Icon = t.icon;
            return (
              <div key={t.label} className="bg-[var(--admin-surface)] px-4 py-3">
                <div className="flex items-center gap-1.5">
                  <Icon size={12} style={{ color: t.tone }} aria-hidden />
                  <span className="admin-label truncate">{t.label}</span>
                </div>
                <p className="admin-stat-value mt-1.5 text-[19px]">{t.value}</p>
                <p className="mt-0.5 truncate font-mono text-[10px] text-[var(--admin-text-dim)]">
                  {t.sub}
                </p>
              </div>
            );
          })}
        </div>
        <div className="bg-[var(--admin-surface)]">
          <StatusMix slices={statusSlices(props.stats.statuses)} />
        </div>
      </div>
      <div className="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--admin-border)] px-4 py-2">
        <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">
          {rangeLabel(props.range)} · slowest{" "}
          <span className="text-[var(--admin-text-muted)]">{fmtLatency(props.stats.maxLatency)}</span>
        </span>
        <button
          type="button"
          onClick={props.onToggleInsights}
          aria-expanded={props.insightsOpen}
          className="flex min-h-11 items-center gap-1.5 rounded-md px-2 text-[12px] text-[var(--admin-text-muted)] transition-colors hover:bg-white/[0.04] hover:text-[var(--admin-text)] focus-visible:bg-white/[0.04] focus-visible:text-[var(--admin-text)] focus-visible:outline-none"
        >
          Window analytics
          <ChevronDown
            size={13}
            aria-hidden
            className={`transition-transform ${props.insightsOpen ? "rotate-180" : ""}`}
          />
        </button>
      </div>
    </Card>
  );
}

// ---------------------------------------------------------------------------
// Row cells
// ---------------------------------------------------------------------------

/** Latency with a share bar scaled to the slowest request in the window.
 *
 *  The number alone does not answer "is this slow?" — 800ms is unremarkable
 *  next to a 1ms provider error and terrible on a 400ms gateway. The fill is
 *  relative to the window's own maximum and anything past the window's p95 is
 *  tinted amber, so the column scans as a shape first and numbers second. */
function LatencyCell(props: { ms: number; p95: number; max: number }) {
  const slow = props.p95 > 0 && props.ms > props.p95;
  const frac = props.max > 0 ? Math.min(1, props.ms / props.max) : 0;
  return (
    <div className="flex flex-col items-end gap-1">
      <NumCell className={slow ? "text-amber-300" : undefined}>{fmtLatency(props.ms)}</NumCell>
      <span className="block w-8 sm:w-12">
        <ProgressBar
          value={frac}
          tone={slow ? "bg-amber-400/70" : "bg-blue-400/55"}
        />
      </span>
    </div>  );
}

/** Cache column — the two cache flags are different systems and are labelled
 *  as such (see the `cache_hit` / `response_cache_hit` note in the API types):
 *  a green bar is the provider's prompt cache, a violet one is wiwi's own
 *  exact-match response cache. */
function CacheCell(props: { l: RequestLogEntry }) {
  const l = props.l;
  if (l.response_cache_hit) return <Badge tone="violet">response</Badge>;
  if (l.cache_hit) {
    const pct = l.tok_in > 0 ? Math.min(100, Math.round((l.tok_cached / l.tok_in) * 100)) : 0;
    return (
      <Badge tone="green" title={`${fmtTokens(l.tok_cached)} prompt tokens read from cache`}>
        {pct > 0 ? `${pct}% cached` : "cached"}
      </Badge>
    );
  }
  return <span className="text-[var(--admin-text-dim)]">—</span>;
}

// ---------------------------------------------------------------------------
// Detail drawer sub-components
// ---------------------------------------------------------------------------

/** Cost values below $0.01 lose their precision at 2 decimals, and scientific
 *  notation in a stat cell is unreadable — widen fixed decimals instead. */
function fmtPreciseUsd(n: number): string {
  const abs = Math.abs(n);
  if (n !== 0 && abs < 0.001) return `$${n.toFixed(6)}`;
  if (abs < 1) return `$${n.toFixed(4)}`;
  return fmtUsd(n);
}

/** A labelled metadata row — stacks on narrow screens so long values are never
 *  squeezed into a 130px remainder. */
function DetailRow(props: { label: string; children: ReactNode }) {
  return (
    <div className="grid grid-cols-1 gap-0.5 py-2 sm:grid-cols-[120px_minmax(0,1fr)] sm:items-baseline sm:gap-3">
      <span className="text-[11px] font-medium text-[var(--admin-text-dim)]">{props.label}</span>
      <span className="min-w-0 break-words text-[12.5px] text-[var(--admin-text)]">{props.children}</span>
    </div>
  );
}

/** A sectioned block with a header and body, used inside the drawer. */
function DetailSection(props: {
  title: string;
  icon: ReactNode;
  children: ReactNode;
  right?: ReactNode;
}) {
  return (
    <section className="admin-detail-section">
      <header className="admin-detail-section-head flex flex-wrap items-center justify-between gap-x-3 gap-y-2">
        <span className="flex items-center gap-2 text-[12px] font-semibold text-[var(--admin-text)]">
          <span className="text-[var(--admin-text-dim)]" aria-hidden>
            {props.icon}
          </span>
          {props.title}
        </span>
        {props.right}
      </header>
      <div className="px-3.5 py-3">{props.children}</div>
    </section>
  );
}

/** Inline copy button with honest feedback (copied / failed) and a 44px touch floor. */
function InlineCopy(props: { text: string; label?: string }) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => () => {
    clearTimeout(timer.current);
  }, []);
  const label = props.label ?? "Copy";
  const currentLabel = state === "copied" ? "Copied" : state === "failed" ? "Copy failed" : label;
  return (
    <button
      type="button"
      onClick={async () => {
        try {
          await navigator.clipboard.writeText(props.text);
          setState("copied");
        } catch {
          setState("failed");
        }
        clearTimeout(timer.current);
        timer.current = setTimeout(() => setState("idle"), 1500);
      }}
      className={`inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-md transition-colors pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50 ${
        state === "copied"
          ? "text-emerald-400"
          : state === "failed"
            ? "text-amber-300"
            : "text-[var(--admin-text-dim)] hover:bg-white/[0.04] hover:text-[var(--admin-text)]"
      }`}
      aria-label={currentLabel}
      title={currentLabel}
    >
      {state === "copied" ? <Check size={13} /> : state === "failed" ? <AlertTriangle size={13} /> : <Copy size={13} />}
    </button>
  );
}

/** Long prompts / thinking traces / error bodies stay skimmable until expanded. */
function CollapsibleText(props: { text: string; className?: string; threshold?: number }) {
  const [expanded, setExpanded] = useState(false);
  const limit = props.threshold ?? 1600;
  const clamped = !expanded && props.text.length > limit;
  return (
    <div>
      <p className={`whitespace-pre-wrap break-words font-mono text-[12px] leading-relaxed ${props.className ?? "text-[var(--admin-text-muted)]"}`}>
        {clamped ? `${props.text.slice(0, limit)}…` : props.text}
      </p>
      {props.text.length > limit && (
        <button
          type="button"
          onClick={() => setExpanded((v) => !v)}
          className="mt-1.5 inline-flex min-h-9 items-center text-[11px] font-medium text-[var(--admin-accent)] hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50 pointer-coarse:min-h-11"
        >
          {expanded ? "Show less" : `Show full text (${fmtInt(props.text.length)} chars)`}
        </button>
      )}
    </div>
  );
}

/** One label + mono value stat cell inside a hairline grid. */
function StatCell(props: { label: string; value: string; sub?: string; dim?: boolean; tone?: string }) {
  return (
    <div className="min-w-0 bg-[var(--admin-surface)] px-3 py-2.5">
      <p className="admin-label truncate">{props.label}</p>
      <p className={`mt-1 font-mono text-[15px] font-semibold tabular-nums ${props.dim ? "text-[var(--admin-text-dim)]" : "text-[var(--admin-text)]"}`} style={props.tone ? { color: props.tone } : undefined}>
        {props.value}
      </p>
      {props.sub && <p className="mt-0.5 truncate font-mono text-[10px] text-[var(--admin-text-dim)]">{props.sub}</p>}
    </div>
  );
}

/** Timing widget: headline stats plus a TTFT vs generation share bar so a slow
 *  request immediately reads as "waited to start" or "streamed slowly". */
function TimingWidget(props: { log: RequestLogEntry }) {
  const l = props.log;
  const ttft = l.ttft_ms > 0 ? l.ttft_ms : null;
  const total = Math.max(0, l.latency_ms);
  const gen = ttft !== null ? Math.max(0, total - ttft) : total;
  const showSplit = ttft !== null && total > ttft && total > 0;
  return (
    <div className="space-y-3">
      <div className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border border-[var(--admin-border)] bg-[var(--admin-border)] sm:grid-cols-4">
        <StatCell label="TTFT" value={ttft !== null ? fmtLatency(ttft) : "—"} dim={ttft === null} sub="first token" />
        <StatCell label="Total time" value={fmtLatency(total)} sub="end to end" />
        <StatCell label="Generation" value={fmtLatency(gen)} sub={ttft !== null ? "after first token" : "total duration"} />
        <StatCell label="Throughput" value={l.tps > 0 ? l.tps.toFixed(1) : "—"} dim={l.tps <= 0} sub="tokens / sec" />
      </div>
      {showSplit && (
        <div>
          <div className="mb-1.5 flex flex-wrap items-center justify-between gap-x-3 gap-y-1 text-[11px] text-[var(--admin-text-muted)]">
            <span className="flex items-center gap-1.5">
              <span className="h-2 w-2 rounded-full" style={{ backgroundColor: TOKEN_COLORS[0] }} aria-hidden />
              First-token wait
              <span className="font-mono tabular-nums text-[var(--admin-text-dim)]">
                {fmtPct(ttft / total)}
              </span>
            </span>
            <span className="flex items-center gap-1.5">
              <span className="h-2 w-2 rounded-full" style={{ backgroundColor: "#22c55e" }} aria-hidden />
              Generation
              <span className="font-mono tabular-nums text-[var(--admin-text-dim)]">
                {fmtPct(gen / total)}
              </span>
            </span>
          </div>
          <div
            className="flex h-2.5 w-full overflow-hidden rounded-full bg-white/[0.04]"
            role="img"
            aria-label={`First-token wait ${fmtLatency(ttft)} of ${fmtLatency(total)} total; generation ${fmtLatency(gen)}`}
          >
            <span style={{ width: `${(ttft / total) * 100}%`, backgroundColor: TOKEN_COLORS[0] }} className="h-full" />
            <span style={{ width: `${(gen / total) * 100}%`, backgroundColor: "#22c55e" }} className="h-full opacity-80" />
          </div>
          <div className="mt-1.5 flex justify-between font-mono text-[10px] tabular-nums text-[var(--admin-text-dim)]">
            <span>0ms</span>
            <span>{fmtLatency(total)}</span>
          </div>
        </div>
      )}
      {!l.was_stream && ttft === null && total > 0 && (
        <p className="text-[11px] leading-relaxed text-[var(--admin-text-dim)]">
          Non-streaming response — no first-token boundary was measured.
        </p>
      )}
    </div>
  );
}

function TokenLine(props: { label: string; value: number; share?: number; color: string }) {
  return (
    <div className="flex items-center justify-between gap-2 text-[11px]">
      <span className="flex min-w-0 items-center gap-1.5 text-[var(--admin-text-muted)]">
        <span className="h-1.5 w-1.5 shrink-0 rounded-full" style={{ backgroundColor: props.color }} aria-hidden />
        <span className="truncate">{props.label}</span>
      </span>
      <span className="font-mono tabular-nums text-[var(--admin-text)]">
        {fmtInt(props.value)}
        {props.share !== undefined && (
          <span className="ml-1.5 text-[10px] text-[var(--admin-text-dim)]">({Math.round(props.share * 100)}%)</span>
        )}
      </span>
    </div>
  );
}

/** Per-request token composition. Unlike the window mix strip, cached tokens
 *  are shown as a SUBSET of input and reasoning as a SUBSET of output — never
 *  summed as disjoint parts. Counts are exact (fmtInt), not abbreviated. */
function TokenBreakdownWidget(props: { log: RequestLogEntry }) {
  const l = props.log;
  const tokIn = Math.max(0, l.tok_in);
  const tokCached = Math.min(tokIn, Math.max(0, l.tok_cached || 0));
  const tokUncached = tokIn - tokCached;
  const tokWrite = Math.max(0, l.tok_cache_creation || 0);
  const tokOut = Math.max(0, l.tok_out);
  const tokReasoning = Math.min(tokOut, Math.max(0, l.tok_reasoning || 0));
  const tokVisible = tokOut - tokReasoning;
  const estimated = Boolean(l.usage_estimated);

  if (tokIn === 0 && tokOut === 0 && tokWrite === 0) {
    return (
      <p className="py-1 text-[12px] text-[var(--admin-text-dim)]">
        No token usage recorded{l.status >= 400 ? " — failed requests that never reach the model bill zero tokens" : ""}.
      </p>
    );
  }

  return (
    <div className="space-y-3">
      <div className="grid gap-3 sm:grid-cols-2">
        {/* Input */}
        <div className="rounded-lg border border-[var(--admin-border)] bg-black/20 p-3">
          <div className="flex items-baseline justify-between gap-2">
            <span className="admin-label">Input tokens</span>
            <span className="font-mono text-[16px] font-semibold tabular-nums text-[var(--admin-text)]">
              {fmtInt(tokIn)}
            </span>
          </div>
          <div className="mt-2 flex h-1.5 w-full overflow-hidden rounded-full bg-white/[0.04]">
            {tokIn > 0 && (
              <>
                <span style={{ width: `${(tokUncached / tokIn) * 100}%`, backgroundColor: TOKEN_COLORS[0] }} className="h-full" />
                <span style={{ width: `${(tokCached / tokIn) * 100}%`, backgroundColor: TOKEN_COLORS[1] }} className="h-full" />
              </>
            )}
          </div>
          <div className="mt-2.5 space-y-1.5">
            <TokenLine label="Uncached input" value={tokUncached} share={tokIn > 0 ? tokUncached / tokIn : undefined} color={TOKEN_COLORS[0]} />
            <TokenLine label="Cached read" value={tokCached} share={tokIn > 0 ? tokCached / tokIn : undefined} color={TOKEN_COLORS[1]} />
            {tokWrite > 0 && <TokenLine label="Cache write" value={tokWrite} color="#eab308" />}
          </div>
        </div>
        {/* Output */}
        <div className="rounded-lg border border-[var(--admin-border)] bg-black/20 p-3">
          <div className="flex items-baseline justify-between gap-2">
            <span className="admin-label">Output tokens</span>
            <span className="font-mono text-[16px] font-semibold tabular-nums text-[var(--admin-text)]">
              {fmtInt(tokOut)}
            </span>
          </div>
          <div className="mt-2 flex h-1.5 w-full overflow-hidden rounded-full bg-white/[0.04]">
            {tokOut > 0 && (
              <>
                <span style={{ width: `${(tokVisible / tokOut) * 100}%`, backgroundColor: TOKEN_COLORS[3] }} className="h-full" />
                <span style={{ width: `${(tokReasoning / tokOut) * 100}%`, backgroundColor: TOKEN_COLORS[2] }} className="h-full" />
              </>
            )}
          </div>
          <div className="mt-2.5 space-y-1.5">
            <TokenLine label="Visible text" value={tokVisible} share={tokOut > 0 ? tokVisible / tokOut : undefined} color={TOKEN_COLORS[3]} />
            <TokenLine label="Reasoning" value={tokReasoning} share={tokOut > 0 ? tokReasoning / tokOut : undefined} color={TOKEN_COLORS[2]} />
          </div>
        </div>
      </div>
      <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--admin-text-dim)]">
        <span>
          Total <span className="font-mono tabular-nums text-[var(--admin-text-muted)]">{fmtInt(tokIn + tokOut)}</span> tokens
          {tokCached > 0 && tokIn > 0 && ` · ${Math.round((tokCached / tokIn) * 100)}% of input from cache`}
        </span>
        {estimated && <Badge tone="amber">estimated usage</Badge>}
      </div>
    </div>
  );
}

/** Cost widget — hairline cells, precise micro-dollar values, no icon clutter. */
function CostWidget(props: { log: RequestLogEntry }) {
  const l = props.log;
  const totalTokens = Math.max(0, l.tok_in) + Math.max(0, l.tok_out);
  const blended = totalTokens > 0 && l.cost > 0 ? (l.cost / totalTokens) * 1_000_000 : null;
  return (
    <div className="grid grid-cols-1 gap-px overflow-hidden rounded-lg border border-[var(--admin-border)] bg-[var(--admin-border)] sm:grid-cols-3">
      <StatCell label="Request cost" value={fmtPreciseUsd(l.cost)} dim={l.cost === 0} />
      <StatCell
        label="Cache savings"
        value={fmtPreciseUsd(l.cache_savings)}
        tone={l.cache_savings > 0 ? "var(--admin-success)" : undefined}
        dim={l.cache_savings === 0}
      />
      <div title="Blended cost per 1M input + output tokens">
        <StatCell label="Blended $ / 1M tok" value={blended !== null ? fmtPreciseUsd(blended) : "—"} dim={blended === null} sub="input + output" />
      </div>
    </div>
  );
}

/** Retry / routing chain — shows the single attempt too, and separates "0 upstream
 *  attempts (rejected before routing)" from a real single provider call. */
function RetryChain(props: { attempts: Attempt[]; logStatus: number }) {
  const steps = props.attempts;
  if (steps.length === 0) {
    return (
      <p className="text-[12px] leading-relaxed text-[var(--admin-text-dim)]">
        No upstream attempts — the request never reached a provider deployment (rejected at
        admission, e.g. by auth, budget, or rate-limit checks).
      </p>
    );
  }
  const max = Math.max(1, ...steps.map((a) => Math.max(0, a.latency_ms)));
  const sumMs = steps.reduce((acc, a) => acc + Math.max(0, a.latency_ms), 0);
  return (
    <div>
      <ol className="space-y-3">
        {steps.map((a, i) => {
          const ok = a.status === "ok";
          const ms = Math.max(0, a.latency_ms);
          return (
            <li key={i} className="rounded-lg border border-[var(--admin-border)] bg-black/20 p-2.5">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                <span className="font-mono text-[10px] font-semibold text-[var(--admin-text-dim)]">
                  #{i + 1}
                </span>
                <span className="min-w-0 break-all font-mono text-[12px] font-medium text-[var(--admin-text)]">
                  {a.deployment || a.model_id || a.provider || "deployment"}
                </span>
                <Badge tone={ok ? "green" : "red"}>
                  <span className="font-mono normal-case tracking-normal">{a.status}</span>
                </Badge>
                <span className="ml-auto font-mono text-[11px] tabular-nums text-[var(--admin-text-muted)]">
                  {fmtLatency(ms)}
                </span>
              </div>
              <div className="mt-1 flex flex-wrap items-center gap-x-2 font-mono text-[10.5px] text-[var(--admin-text-dim)]">
                <span>
                  {a.provider || "—"} · key {a.key || "—"}
                </span>
                {a.model_id && a.deployment && !a.deployment.endsWith(a.model_id) && (
                  <span>· model {a.model_id}</span>
                )}
              </div>
              <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-white/[0.03]">
                <div
                  className={`h-full rounded-full ${ok ? "bg-emerald-400/70" : "bg-red-400/70"}`}
                  style={{ width: `${Math.max(ms > 0 ? 2 : 0, (ms / max) * 100)}%` }}
                  title={`${fmtLatency(ms)} (${fmtPct(ms / max)} of slowest attempt)`}
                />
              </div>
            </li>
          );
        })}
      </ol>
      {steps.length > 1 && (
        <p className="mt-2.5 text-[11px] text-[var(--admin-text-dim)]">
          Upstream attempts total <span className="font-mono text-[var(--admin-text-muted)]">{fmtLatency(sumMs)}</span>
          {props.logStatus >= 400 ? " · final attempt failed" : ` · ${steps.length - 1} failed before success`}.
        </p>
      )}
    </div>
  );
}

// -- JSON syntax highlighting (reuses the shared .tok-* palette) ---------------

const JSON_TOKEN_RE = /("(?:\\.|[^"\\])*")(\s*:)?|\b(true|false|null)\b|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/g;

function jsonHighlight(code: string): ReactNode[] {
  // Bound regex work on pathological multi-MB bodies.
  if (code.length > 250_000) return [code];
  const out: ReactNode[] = [];
  let last = 0;
  let k = 0;
  for (const m of code.matchAll(JSON_TOKEN_RE)) {
    const idx = m.index ?? 0;
    if (idx > last) out.push(code.slice(last, idx));
    if (m[1] !== undefined) {
      out.push(
        <span key={k++} className={m[2] ? "tok-key" : "tok-str"}>
          {m[1]}
        </span>,
      );
      if (m[2]) out.push(m[2]);
    } else if (m[3] !== undefined) {
      out.push(
        <span key={k++} className="tok-bool">
          {m[0]}
        </span>,
      );
    } else {
      out.push(
        <span key={k++} className="tok-num">
          {m[0]}
        </span>,
      );
    }
    last = idx + m[0].length;
  }
  if (last < code.length) out.push(code.slice(last));
  return out;
}

function stringifyJson(value: unknown): string {
  try {
    return JSON.stringify(value, null, 2) ?? String(value);
  } catch {
    return String(value);
  }
}

function JsonBlock(props: { value: unknown; label: string }) {
  const text = useMemo(() => stringifyJson(props.value), [props.value]);
  const nodes = useMemo(() => jsonHighlight(text), [text]);
  return (
    <pre
      tabIndex={0}
      role="region"
      aria-label={props.label}
      className="max-h-[480px] overflow-auto rounded-lg border border-[var(--admin-border)] bg-black/30 p-3 font-mono text-[11px] leading-relaxed focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50"
    >
      <code className="detail-code-text">{nodes}</code>
    </pre>
  );
}

// -- request pretty view -------------------------------------------------------

function formatToolArgs(args: unknown): string {
  if (typeof args === "string") {
    const trimmed = args.trim();
    if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
      try {
        return JSON.stringify(JSON.parse(trimmed), null, 2);
      } catch {
        // Truncated or non-JSON string arguments — show verbatim.
      }
    }
    return args;
  }
  if (args === undefined) return "";
  return stringifyJson(args);
}

function contentText(c: unknown): string {
  if (typeof c === "string") return c;
  if (!Array.isArray(c)) return "";
  const parts: string[] = [];
  for (const p of c) {
    if (typeof p === "string") {
      parts.push(p);
    } else if (p && typeof p === "object") {
      const part = p as Record<string, unknown>;
      if (part.type === "image_url" || part.type === "image") parts.push("[image]");
      else if (typeof part.text === "string") parts.push(part.text);
      else if (part.type === "tool_result") {
        const inner = contentText(part.content);
        if (inner) parts.push(inner);
      }
    }
  }
  return parts.filter((s) => s !== "").join("\n");
}

interface ToolBlock {
  name: string;
  id?: string;
  args: string;
}

interface NormalizedMsg {
  role: string;
  text: string;
  tools: ToolBlock[];
  callId?: string;
}

function normalizeMessage(msg: unknown): NormalizedMsg | null {
  if (!msg || typeof msg !== "object") return null;
  const m = msg as Record<string, unknown>;
  const role = typeof m.role === "string" ? m.role : m.tool_call_id ? "tool" : "unknown";
  const tools: ToolBlock[] = [];
  if (Array.isArray(m.tool_calls)) {
    for (const tc of m.tool_calls) {
      if (!tc || typeof tc !== "object") continue;
      const call = tc as Record<string, unknown>;
      const fn = call.function && typeof call.function === "object" ? (call.function as Record<string, unknown>) : {};
      tools.push({
        name: String(fn.name ?? call.name ?? "tool"),
        id: call.id ? String(call.id) : undefined,
        args: formatToolArgs(fn.arguments ?? call.arguments),
      });
    }
  }
  if (Array.isArray(m.content)) {
    for (const p of m.content) {
      if (!p || typeof p !== "object") continue;
      const part = p as Record<string, unknown>;
      if (part.type === "tool_use") {
        tools.push({
          name: String(part.name ?? "tool"),
          id: part.id ? String(part.id) : undefined,
          args: formatToolArgs(part.input),
        });
      }
    }
  }
  const text = contentText(m.content);
  if (!text && tools.length === 0 && role === "unknown") return null;
  return {
    role,
    text,
    tools,
    callId: m.tool_call_id ? String(m.tool_call_id) : undefined,
  };
}

function ToolCallCard(props: { name: string; id?: string; args: string }) {
  return (
    <div className="rounded-md border border-blue-500/15 bg-blue-500/[0.04] px-2.5 py-2">
      <div className="flex flex-wrap items-center gap-1.5">
        <Wrench size={11} className="shrink-0 text-blue-400" aria-hidden />
        <span className="font-mono text-[11px] font-semibold text-blue-300">{props.name}</span>
        {props.id && (
          <span className="min-w-0 truncate font-mono text-[10px] text-[var(--admin-text-dim)]" title={props.id}>
            {props.id}
          </span>
        )}
      </div>
      {props.args && (
        <pre className="mt-1 overflow-x-auto whitespace-pre-wrap break-words font-mono text-[11px] leading-relaxed text-[var(--admin-text-muted)]">
          {props.args}
        </pre>
      )}
    </div>
  );
}

const ROLE_TONE: Record<string, string> = {
  user: "text-sky-400",
  assistant: "text-emerald-400",
  system: "text-amber-300",
  developer: "text-amber-300",
  tool: "text-violet-300",
};

function requestParamChips(body: Record<string, unknown>): string[] {
  const chips: string[] = [];
  const mt = body.max_tokens ?? body.max_completion_tokens;
  if (typeof mt === "number") chips.push(`max_tokens ${fmtInt(mt)}`);
  if (typeof body.temperature === "number") chips.push(`temp ${body.temperature}`);
  if (typeof body.top_p === "number") chips.push(`top_p ${body.top_p}`);
  if (typeof body.stream === "boolean") chips.push(`stream ${body.stream}`);
  if (Array.isArray(body.tools) && body.tools.length > 0) {
    chips.push(`${body.tools.length} tool${body.tools.length === 1 ? "" : "s"}`);
  }
  const reasoning = body.reasoning_effort ?? (body.reasoning && typeof body.reasoning === "object" ? (body.reasoning as Record<string, unknown>).effort : undefined);
  if (typeof reasoning === "string") chips.push(`reasoning ${reasoning}`);
  return chips;
}

/** Pretty-printed request body — OpenAI chat, Anthropic messages, Responses API
 *  `input`, and a JSON fallback so non-chat payloads (embeddings etc.) never
 *  render a blank pane. */
function PrettyMessages(props: { body: RequestLogEntry["request_body"] }) {
  const body = props.body;
  if (!body || typeof body !== "object" || Array.isArray(body)) {
    return <JsonBlock value={body} label="Request body" />;
  }
  const b = body as Record<string, unknown>;
  const msgs: NormalizedMsg[] = [];
  const sysText = contentText(b.system);
  if (sysText) msgs.push({ role: "system", text: sysText, tools: [] });

  const rawList = Array.isArray(b.messages) ? b.messages : Array.isArray(b.input) ? b.input : null;
  if (rawList) {
    for (const m of rawList) {
      const n = normalizeMessage(m);
      if (n) msgs.push(n);
    }
  } else if (typeof b.input === "string" && b.input) {
    msgs.push({ role: "user", text: b.input, tools: [] });
  }
  if (b.instructions && typeof b.instructions === "string" && msgs.length > 0 && !sysText) {
    msgs.unshift({ role: "developer", text: b.instructions, tools: [] });
  }

  const chips = requestParamChips(b);
  return (
    <div className="space-y-2.5">
      {chips.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {chips.map((c) => (
            <span key={c} className="rounded-md border border-[var(--admin-border)] bg-black/20 px-2 py-0.5 font-mono text-[10.5px] text-[var(--admin-text-muted)]">
              {c}
            </span>
          ))}
        </div>
      )}
      {msgs.length === 0 ? (
        <JsonBlock value={body} label="Request body" />
      ) : (
        msgs.map((m, i) => (
          <div key={i} className="rounded-lg border border-[var(--admin-border)] bg-black/20 p-2.5">
            <div className="mb-1.5 flex flex-wrap items-center gap-x-2 gap-y-1">
              <span className={`text-[10.5px] font-semibold uppercase tracking-wider ${ROLE_TONE[m.role] ?? "text-zinc-400"}`}>
                {m.role}
              </span>
              {m.callId && (
                <span className="font-mono text-[10px] text-[var(--admin-text-dim)]" title={m.callId}>
                  tool_call_id: {m.callId}
                </span>
              )}
            </div>
            {m.text ? (
              <CollapsibleText text={m.text} threshold={1800} />
            ) : m.tools.length === 0 ? (
              <p className="font-mono text-[11px] italic text-[var(--admin-text-dim)]">(empty content)</p>
            ) : null}
            {m.tools.length > 0 && (
              <div className={`space-y-1.5 ${m.text ? "mt-2" : ""}`}>
                {m.tools.map((t, j) => (
                  <ToolCallCard key={j} name={t.name} id={t.id} args={t.args} />
                ))}
              </div>
            )}
          </div>
        ))
      )}
    </div>
  );
}

/** Pretty-printed response content (thinking, text, tool calls, stop reason). */
function PrettyResponse(props: { resp: Record<string, unknown> | string }) {
  if (typeof props.resp === "string") {
    return (
      <div className="rounded-lg border border-emerald-500/15 bg-emerald-500/[0.04] p-2.5">
        <CollapsibleText text={props.resp} className="text-[var(--admin-text)]" />
      </div>
    );
  }
  const r = props.resp;
  const text = typeof r.text === "string" ? r.text : "";
  const stopReason = typeof r.stop_reason === "string" ? r.stop_reason : "";
  const truncated = stopReason === "length" || stopReason === "max_tokens";
  const thinking = Array.isArray(r.thinking)
    ? r.thinking
        .map((t) => (typeof t === "string" ? t : t && typeof t === "object" ? String((t as Record<string, unknown>).text ?? "") : ""))
        .filter((s) => s !== "")
        .join("\n\n")
    : "";
  const toolCalls: ToolBlock[] = Array.isArray(r.tool_calls)
    ? r.tool_calls.map((tc) => {
        const call = tc && typeof tc === "object" ? (tc as Record<string, unknown>) : {};
        return {
          name: String(call.name ?? "tool"),
          id: call.id ? String(call.id) : undefined,
          args: formatToolArgs(call.arguments),
        };
      })
    : [];
  const hasStructured = Boolean(text || thinking || toolCalls.length > 0);

  return (
    <div className="space-y-2.5">
      {stopReason && (
        <div className="flex flex-wrap items-center gap-2">
          <span className="admin-label">Stop reason</span>
          <Badge tone={truncated ? "amber" : "gray"} title={truncated ? "Generation stopped by token limit — output may be truncated" : undefined}>
            {stopReason}
          </Badge>
          {truncated && (
            <span className="text-[11px] text-amber-300">Output hit the token limit and may be incomplete</span>
          )}
        </div>
      )}
      {thinking && (
        <div className="rounded-lg border border-violet-500/15 bg-violet-500/[0.04] p-2.5">
          <div className="mb-1.5 flex items-center gap-1.5">
            <Brain size={12} className="text-violet-400" aria-hidden />
            <span className="text-[10.5px] font-semibold uppercase tracking-wider text-violet-300">Thinking</span>
          </div>
          <CollapsibleText text={thinking} threshold={1400} className="text-violet-200/85" />
        </div>
      )}
      {text && (
        <div className="rounded-lg border border-emerald-500/15 bg-emerald-500/[0.04] p-2.5">
          <div className="mb-1.5 flex items-center justify-between gap-2">
            <span className="flex items-center gap-1.5">
              <MessageSquare size={12} className="text-emerald-400" aria-hidden />
              <span className="text-[10.5px] font-semibold uppercase tracking-wider text-emerald-300">Response</span>
            </span>
            <InlineCopy text={text} label="Copy response text" />
          </div>
          <CollapsibleText text={text} threshold={4000} className="text-[var(--admin-text)]" />
        </div>
      )}
      {toolCalls.length > 0 && (
        <div className="space-y-1.5">
          {toolCalls.map((tc, i) => (
            <ToolCallCard key={i} name={tc.name} id={tc.id} args={tc.args} />
          ))}
        </div>
      )}
      {!hasStructured && (
        r.response !== undefined ? (
          <JsonBlock value={r.response} label="Raw provider response" />
        ) : Object.keys(r).length > 0 ? (
          <JsonBlock value={r} label="Response body" />
        ) : (
          <p className="py-3 text-center text-[12px] text-[var(--admin-text-dim)]">
            No response content captured
          </p>
        )
      )}
    </div>
  );
}

/** Tabbed Request/Response viewer with pretty and JSON modes. */
function PromptResponseSection(props: { log: RequestLogEntry }) {
  const { log } = props;
  const hasRequest = log.request_body != null;
  const hasResponse = log.response_body != null;
  const [tab, setTab] = useState<"request" | "response">(hasRequest ? "request" : "response");
  const [mode, setMode] = useState<"pretty" | "json">("pretty");

  if (!hasRequest && !hasResponse) {
    return (
      <DetailSection title="Request & Response" icon={<ArrowLeftRight size={13} />}>
        <div className="py-3 text-center">
          <p className="text-[12px] text-[var(--admin-text-muted)]">Prompt logging is off</p>
          <p className="mx-auto mt-1.5 max-w-[420px] text-[11px] leading-relaxed text-[var(--admin-text-dim)]">
            Set{" "}
            <code className="rounded bg-white/[0.05] px-1 py-0.5 font-mono text-[10.5px] text-[var(--admin-text-muted)]">
              store_prompts_in_spend_logs: true
            </code>{" "}
            in <code className="font-mono text-[10.5px]">wiwi.yaml</code> to capture full request and response bodies.
          </p>
        </div>
      </DetailSection>
    );
  }

  const activeTab: "request" | "response" =
    tab === "request" && !hasRequest ? "response" : tab === "response" && !hasResponse ? "request" : tab;
  const raw = activeTab === "request" ? log.request_body : log.response_body;

  return (
    <DetailSection
      title="Request & Response"
      icon={<ArrowLeftRight size={13} />}
      right={
        <div className="flex flex-wrap items-center gap-1.5">
          <SegmentControl
            ariaLabel="Request or response body"
            value={activeTab}
            onChange={(v) => setTab(v as "request" | "response")}
            options={[
              { value: "request", label: "Request", disabled: !hasRequest, title: hasRequest ? "Request body" : "No request body recorded" },
              { value: "response", label: "Response", disabled: !hasResponse, title: hasResponse ? "Response body" : "No response body recorded" },
            ]}
          />
          <div className="flex items-center gap-1.5">
            <SegmentControl
              ariaLabel="Body view mode"
              value={mode}
              onChange={(v) => setMode(v as "pretty" | "json")}
              options={[
                { value: "pretty", label: "Pretty" },
                { value: "json", label: "JSON" },
              ]}
            />
            <InlineCopy text={stringifyJson(raw)} label={`Copy ${activeTab} JSON`} />
          </div>
        </div>
      }
    >
      {mode === "json" ? (
        <JsonBlock value={raw} label={`${activeTab === "request" ? "Request" : "Response"} JSON body`} />
      ) : activeTab === "request" ? (
        <PrettyMessages body={log.request_body} />
      ) : (
        <PrettyResponse resp={log.response_body as Record<string, unknown> | string} />
      )}
    </DetailSection>
  );
}

// ---------------------------------------------------------------------------
// The main page
// ---------------------------------------------------------------------------

export function RequestLogsPage() {
  const qc = useQueryClient();
  const [live, setLive] = useState(false);
  const [q, setQ] = useState("");
  const [model, setModel] = useState("all");
  const [providerSel, setProviderSel] = useState("all");
  const [status, setStatus] = useState<StatusFilter>("all");
  const [surface, setSurface] = useState("all");
  const [range, setRange] = useState<RangeFilter>(DEFAULT_RANGE);
  const [selected, setSelected] = useState<RequestLogEntry | null>(null);
  const [insights, setInsights] = useState(false);
  const now = useNow(15_000);

  const query = useQuery({
    queryKey: ["request-logs"],
    queryFn: getRequestLogs,
    refetchInterval: 30_000,
  });

  const connected = useAdminStream("log.created", (data) => {
    if (!live) return;
    const evt = asRequestEntry(data);
    if (!evt) return;
    // Write to a page-private key, never the shared ["request-logs"] one.
    // That key is read by Dashboard, Analytics, Budgets and Providers, and
    // getRequestLogs requests limit 10000 — so truncating it to 500 here made
    // every other mounted page recompute its aggregates over 500 events until
    // the next poll, silently under-reporting (AUDIT #255).
    qc.setQueryData<{ logs: RequestLogEntry[] }>(["request-logs", "live"], (old) => {
      if (!old) return { logs: [evt] };
      // Dedupe by request_id — the poll will replace this eventually, but
      // avoid showing the same event twice in the meantime.
      if (old.logs.some((l) => l.request_id === evt.request_id)) return old;
      return { logs: [evt, ...old.logs].slice(0, 500) };
    });
  });

  // Live events are prepended to the polled page so a new request appears
  // immediately without the 500-row ring ever touching the shared cache.
  const liveQuery = useQuery<{ logs: RequestLogEntry[] }>({
    queryKey: ["request-logs", "live"],
    queryFn: () => ({ logs: [] }),
    staleTime: Infinity,
    enabled: false,
  });

  const all = useMemo(() => {
    const polled = query.data?.logs ?? EMPTY;
    const liveRows = liveQuery.data?.logs ?? EMPTY;
    if (!liveRows.length) return polled;
    const seen = new Set(polled.map((l) => l.request_id));
    const fresh = liveRows.filter((l) => !seen.has(l.request_id));
    return fresh.length ? [...fresh, ...polled] : polled;
  }, [query.data, liveQuery.data]);

  const filtered = useMemo(() => {
    const needle = q.trim().toLowerCase();
    // `now` (not Date.now()) keeps the window sliding with the 15s clock tick,
    // so rows age out of the view even when the poll returns identical data
    // and react-query's structural sharing leaves `all` referentially stable.
    const minTs = range === "all" ? 0 : now / 1000 - RANGE_SECS[range];
    return all.filter((l) => {
      if (l.ts < minTs) return false;
      if (model !== "all" && l.model_group !== model) return false;
      if (providerSel !== "all" && l.provider !== providerSel) return false;
      if (surface !== "all" && l.surface !== surface) return false;
      if (!statusIn(l.status, status)) return false;
      if (needle) {
        const hay =
          `${l.key_alias}\n${l.model_group}\n${l.provider}\n${l.request_id}`.toLowerCase();
        if (!hay.includes(needle)) return false;
      }
      return true;
    });
  }, [all, q, model, providerSel, status, surface, range, now]);

  // Rows inside the time window but before the other filters — lets the empty
  // state tell "nothing happened in this window" apart from "your filters hide
  // everything", which need different advice.
  const inRange = useMemo(() => {
    if (range === "all") return all.length;
    const minTs = now / 1000 - RANGE_SECS[range];
    return all.filter((l) => l.ts >= minTs).length;
  }, [all, range, now]);

  // Cap the rendered rows (see ROWS_PER_PAGE). Reset whenever the result set
  // changes shape, so switching 24h → 5m and back does not leave a stale
  // "show more" expansion in place.
  const [visible, setVisible] = useState(ROWS_PER_PAGE);
  useEffect(() => {
    setVisible(ROWS_PER_PAGE);
  }, [range, q, model, providerSel, status, surface]);
  const visibleRows = useMemo(
    () => (filtered.length > visible ? filtered.slice(0, visible) : filtered),
    [filtered, visible],
  );

  const modelOpts = useMemo(() => distinctOptions(all, (l) => l.model_group, "All models"), [all]);
  const providerOpts = useMemo(() => distinctOptions(all, (l) => l.provider, "All providers"), [all]);
  const surfaceOpts = useMemo(
    () => distinctOptions(all, (l) => l.surface, "All surfaces", CANONICAL_SURFACES),
    [all],
  );

  // Aggregates for the overview band, over the same filtered set the table
  // renders — so the band and the rows can never tell different stories.
  const stats = useMemo<WindowStats>(() => {
    const total = filtered.length;
    let errors = 0;
    let streamed = 0;
    let tokIn = 0;
    let tokCached = 0;
    let tokReasoning = 0;
    let tokOut = 0;
    let cost = 0;
    let savings = 0;
    let maxLatency = 0;
    const latencies: number[] = [];
    const tps: number[] = [];
    for (const l of filtered) {
      if (l.status >= 400) errors += 1;
      if (l.was_stream) streamed += 1;
      tokIn += l.tok_in;
      tokCached += l.tok_cached;
      tokReasoning += l.tok_reasoning;
      tokOut += l.tok_out;
      cost += l.cost;
      savings += l.cache_savings;
      if (l.latency_ms > 0) {
        latencies.push(l.latency_ms);
        if (l.latency_ms > maxLatency) maxLatency = l.latency_ms;
      }
      if (l.tps > 0) tps.push(l.tps);
    }
    return {
      total,
      errors,
      errorRate: total > 0 ? errors / total : 0,
      latencies,
      maxLatency,
      avgLatency: mean(latencies),
      p95Latency: p95(latencies),
      avgTps: mean(tps),
      streamed,
      tokIn,
      tokCached,
      tokReasoning,
      tokOut,
      cost,
      savings,
      statuses: filtered.map((l) => l.status),
    };
  }, [filtered]);

  const tokenParts = useMemo(
    () => [
      { label: "input", value: stats.tokIn, color: TOKEN_COLORS[0] },
      { label: "cached", value: stats.tokCached, color: TOKEN_COLORS[1] },
      { label: "reasoning", value: stats.tokReasoning, color: TOKEN_COLORS[2] },
      { label: "output", value: stats.tokOut, color: TOKEN_COLORS[3] },
    ],
    [stats],
  );

  const filtersActive =
    q.trim() !== "" ||
    model !== "all" ||
    providerSel !== "all" ||
    status !== "all" ||
    surface !== "all";

  const resetFilters = () => {
    setQ("");
    setModel("all");
    setProviderSel("all");
    setStatus("all");
    setSurface("all");
  };

  return (
    <div>
      <PageHeader
        title="Request logs"
        subtitle="Gateway requests, newest first"
        right={<LiveTail live={live} onToggle={setLive} connected={connected} />}
      />

      {/* Filter deck — one instrument band instead of free-floating widgets.
          Status and range are segmented pills (flipped between constantly);
          model / provider / surface stay dropdowns because their option sets
          are unbounded. */}
      <div className="admin-filter-deck mb-3" role="search">
        <SearchInput
          value={q}
          onChange={setQ}
          placeholder="filter key / model / provider / request id…"
          className="w-full sm:w-64"
        />
        <span aria-hidden className="admin-filter-deck-rule hidden lg:block" />
        <Select
          value={model}
          onChange={setModel}
          options={modelOpts}
          aria-label="Filter by model"
          className="h-8 w-[150px] text-[12px] pointer-coarse:h-11"
        />
        <Select
          value={providerSel}
          onChange={setProviderSel}
          options={providerOpts}
          aria-label="Filter by provider"
          className="h-8 w-[160px] text-[12px] pointer-coarse:h-11"
        />
        <Select
          value={surface}
          onChange={setSurface}
          options={surfaceOpts}
          aria-label="Filter by surface"
          className="h-8 w-[145px] text-[12px] pointer-coarse:h-11"
        />
        <span aria-hidden className="admin-filter-deck-rule hidden md:block" />
        <SegmentControl
          ariaLabel="Filter by status"
          value={status}
          onChange={(v) => setStatus(v as StatusFilter)}
          options={[
            { value: "all", label: "All", title: "All statuses" },
            { value: "2xx", label: "2xx" },
            { value: "4xx", label: "4xx" },
            { value: "5xx", label: "5xx" },
          ]}
        />
        <SegmentControl
          ariaLabel="Filter by time range"
          value={range}
          onChange={(v) => setRange(v as RangeFilter)}
          options={RANGE_OPTIONS.map((o) => ({
            value: o.value,
            label:
              o.value === "all"
                ? "All"
                : o.label.replace("Last ", "").replace(" minutes", "m").replace(" hours", "h").replace(" days", "d"),
            title: o.label,
          }))}
        />
        {filtersActive && (
          <Button
            variant="ghost"
            onClick={resetFilters}
            className="h-8 px-2.5 text-[12px] pointer-coarse:h-11"
            title="Clear the search box and every filter"
          >
            <X size={12} aria-hidden />
            Reset
          </Button>
        )}
      </div>

      {stats.total > 0 && (
        <WindowOverview
          stats={stats}
          range={range}
          insightsOpen={insights}
          onToggleInsights={() => setInsights((v) => !v)}
        />
      )}

      {insights && stats.total > 0 && (
        <div className="mb-3 grid gap-3 lg:grid-cols-2">
          <VisualCard
            title="Latency distribution"
            subtitle={`${fmtInt(stats.latencies.length)} timed requests in ${rangeLabel(range)}`}
            icon={Timer}
          >
            <LatencyRibbon profile={latencyProfile(stats.latencies)} />
          </VisualCard>
          <VisualCard
            title="Token mix"
            subtitle="input · cached · reasoning · output"
            icon={Layers}
          >
            <TokenRibbon parts={tokenParts} />
          </VisualCard>
        </div>
      )}

      {query.isLoading && <LogsSkeleton rows={8} />}
      {query.error && <ErrorText>{query.error.message}</ErrorText>}

      {!query.isLoading && !query.error && filtered.length === 0 && (
        <Card>
          {all.length === 0 ? (
            <EmptyState icon={Inbox} title="No requests logged yet">
              Requests sent through <code className="font-mono text-[12px]">/v1/chat/completions</code>,{" "}
              <code className="font-mono text-[12px]">/v1/messages</code> or{" "}
              <code className="font-mono text-[12px]">/v1/responses</code> appear here as they
              complete.
            </EmptyState>
          ) : inRange === 0 ? (
            <EmptyState
              icon={Timer}
              title={`Nothing in the ${rangeLabel(range)}`}
              action={
                <Button variant="ghost" onClick={() => setRange("all")}>
                  Show all time
                </Button>
              }
            >
              The gateway still holds {fmtInt(all.length)} older events in its ring — the traffic
              you are looking for may simply predate this window.
            </EmptyState>
          ) : (
            <EmptyState
              icon={Inbox}
              title="No events match these filters"
              action={
                <Button variant="ghost" onClick={resetFilters}>
                  Reset filters
                </Button>
              }
            >
              {fmtInt(inRange)} requests fall inside this window; the search box and the dropdowns
              above are excluding all of them.
            </EmptyState>
          )}
        </Card>
      )}

      {filtered.length > 0 && (
        <Card>
          <LogsTable
            className="admin-table-logs"
            maxHeight={640}
            head={HEAD.map((h) => h.label)}
            colClass={HEAD.map((h) => h.cls)}
          >
            {visibleRows.map((l, i) => (
              <LogRow
                key={`${l.request_id}:${l.ts}`}
                zebra={i}
                ariaLabel={`request ${l.request_id}`}
                onClick={() => setSelected(l)}
              >
                <TimeAgo
                  ts={l.ts}
                  nowMs={now}
                  className={`border-l-2 pl-2 ${accentBar(l)}`}
                />
                <LogTD className={`${COL.key} font-medium`} title={l.key_alias}>
                  {l.key_alias || "—"}
                </LogTD>
                <LogTD className="max-w-[92px] truncate sm:max-w-[220px]" title={l.model_group}>
                  {l.model_group || "—"}
                </LogTD>
                <LogTD
                  className={`${COL.provider} text-[var(--admin-text-muted)]`}
                  title={`${l.provider} / ${l.provider_key_label}`}
                >
                  {l.provider || "—"} / {l.provider_key_label || "—"}
                </LogTD>
                <LogTD>
                  <StatusBadge status={l.status} errorCode={l.error_code} />
                </LogTD>
                <LogTD className={COL.tokIn}>
                  <NumCell className={dimZero(l.tok_in)}>{fmtTokens(l.tok_in)}</NumCell>
                </LogTD>
                <LogTD className={COL.tokCached}>
                  <NumCell className={dimZero(l.tok_cached)}>{fmtTokens(l.tok_cached)}</NumCell>
                </LogTD>
                <LogTD className={COL.tokReasoning}>
                  <NumCell className={dimZero(l.tok_reasoning)}>{fmtTokens(l.tok_reasoning)}</NumCell>
                </LogTD>
                <LogTD className={COL.tokOut}>
                  <NumCell className={dimZero(l.tok_out)}>{fmtTokens(l.tok_out)}</NumCell>
                </LogTD>
                <LogTD className={COL.tps}>
                  {l.tps > 0 ? (
                    <NumCell>{l.tps.toFixed(1)}</NumCell>
                  ) : (
                    <span className="font-mono text-[var(--admin-text-dim)]">—</span>
                  )}
                </LogTD>
                <LogTD className={COL.ttft}>
                  {l.ttft_ms > 0 ? (
                    <NumCell>{fmtLatency(l.ttft_ms)}</NumCell>
                  ) : (
                    <span className="font-mono text-[var(--admin-text-dim)]">—</span>
                  )}
                </LogTD>
                <LogTD className={COL.latency}>
                  <LatencyCell ms={l.latency_ms} p95={stats.p95Latency} max={stats.maxLatency} />
                </LogTD>
                <LogTD className={COL.cost}>
                  <span
                    className={`font-mono tabular-nums ${
                      l.cost > 0 ? "" : "text-[var(--admin-text-dim)]"
                    }`}
                  >
                    {fmtUsd(l.cost)}
                  </span>
                </LogTD>
                <LogTD className={COL.cache}>
                  <CacheCell l={l} />
                </LogTD>
                <LogTD className={COL.open}>
                  <ChevronRight
                    size={14}
                    aria-hidden
                    className="ml-auto text-[var(--admin-text-dim)] opacity-0 transition-opacity group-hover:opacity-100 group-focus-visible:opacity-100 pointer-coarse:opacity-60"
                  />
                </LogTD>
              </LogRow>
            ))}
          </LogsTable>
        </Card>
      )}

      <div className="mt-2 flex flex-wrap items-center justify-between gap-3 px-1">
        <LogsFooter shown={filtered.length} total={all.length} />
        {filtered.length > visibleRows.length && (
          <div className="flex items-center gap-3">
            <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">
              showing {fmtInt(visibleRows.length)} of {fmtInt(filtered.length)}
            </span>
            <button
              type="button"
              onClick={() => setVisible((v) => v + ROWS_PER_PAGE)}
              className="min-h-11 rounded-md border border-[var(--admin-border)] px-4 text-[12px] font-medium transition-colors hover:bg-white/5 focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2"
            >
              Show {fmtInt(Math.min(ROWS_PER_PAGE, filtered.length - visibleRows.length))} more
            </button>
          </div>
        )}
      </div>

      {/* ── Slide-in detail drawer ── */}
      <Drawer
        open={selected !== null}
        onClose={() => setSelected(null)}
        width={680}
        ariaLabelledBy="log-detail-title"
      >
        {selected && (() => {
          const idx = filtered.findIndex((f) => f.request_id === selected.request_id);
          return (
            <LogDetail
              key={selected.request_id}
              log={selected}
              onClose={() => setSelected(null)}
              index={idx >= 0 ? idx : undefined}
              total={filtered.length}
              onStep={(delta) => {
                if (idx < 0) return;
                const next = filtered[idx + delta];
                if (next) setSelected(next);
              }}
            />
          );
        })()}
      </Drawer>
    </div>
  );
}

/** Zero token counts are real data, but in a wall of numbers they are the
 *  loudest thing on the row. Dimming them keeps the eye on the values that
 *  differ. */
function dimZero(n: number): string | undefined {
  return n === 0 ? "text-[var(--admin-text-dim)]" : undefined;
}

// ---------------------------------------------------------------------------
// LogDetail — the full content of the slide-in drawer
// ---------------------------------------------------------------------------

function LogDetail(props: {
  log: RequestLogEntry;
  onClose: () => void;
  index?: number;
  total?: number;
  onStep?: (delta: number) => void;
}) {
  const { log: l } = props;
  const ok = l.status < 400;
  const hasPrev = props.index !== undefined && props.index > 0;
  const hasNext =
    props.index !== undefined && props.total !== undefined && props.index < props.total - 1;
  const hasWarnings = Array.isArray(l.translation_warnings) && l.translation_warnings.length > 0;

  return (
    <>
      {/* Drawer header — sticky navigation bar + identity */}
      <header className="shrink-0 border-b border-white/[0.06] px-4 pb-4 pt-3 sm:px-5">
        <div className="mb-2 flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <span className="admin-label">Request detail</span>
            {props.index !== undefined && props.total !== undefined && (
              <span className="font-mono text-[10.5px] tabular-nums text-[var(--admin-text-dim)]">
                {props.index + 1} / {fmtInt(props.total)}
              </span>
            )}
          </div>
          <div className="flex items-center gap-0.5">
            <IconButton
              label="Previous request"
              onClick={() => props.onStep?.(-1)}
              disabled={!hasPrev}
              className="disabled:opacity-30 disabled:hover:bg-transparent"
            >
              <ChevronLeft size={17} />
            </IconButton>
            <IconButton
              label="Next request"
              onClick={() => props.onStep?.(1)}
              disabled={!hasNext}
              className="disabled:opacity-30 disabled:hover:bg-transparent"
            >
              <ChevronRight size={17} />
            </IconButton>
            <span className="mx-1 h-4 w-px bg-[var(--admin-border)]" aria-hidden />
            <IconButton label="Close" onClick={props.onClose}>
              <X size={16} />
            </IconButton>
          </div>
        </div>
        <h3
          id="log-detail-title"
          className="break-words text-[17px] font-semibold leading-snug tracking-[-0.01em] text-[var(--admin-text)]"
        >
          {l.model_group || "—"}
        </h3>
        <div className="mt-2 flex flex-wrap items-center gap-1.5">
          <StatusBadge status={l.status} errorCode={l.error_code} />
          {l.surface && <Badge tone="gray">{l.surface}</Badge>}
          {l.was_stream && <Badge tone="blue">stream</Badge>}
          {l.response_cache_hit && <Badge tone="violet">response cache</Badge>}
          {l.cache_hit && <Badge tone="green">prompt cache</Badge>}
        </div>
        <p className="mt-2 flex flex-wrap items-center gap-x-1.5 gap-y-1 font-mono text-[11px] text-[var(--admin-text-dim)]">
          <span>{fmtDateTime(l.ts)}</span>
          <span aria-hidden>·</span>
          <span className="text-[var(--admin-text-muted)]">{l.key_alias || "master key"}</span>
          <span aria-hidden>·</span>
          <span>
            {l.provider
              ? `${l.provider}${l.provider_key_label ? ` / ${l.provider_key_label}` : ""}`
              : "not routed"}
          </span>
        </p>
      </header>

      {/* Scrollable body */}
      <div className="flex-1 space-y-3 overflow-y-auto p-3 sm:p-4">
        {/* Request ID row */}
        <div className="flex items-center gap-2 rounded-lg border border-[var(--admin-border)] bg-white/[0.02] py-1.5 pl-3 pr-1.5">
          <Hash size={13} className="shrink-0 text-[var(--admin-text-dim)]" aria-hidden />
          <span className="admin-label shrink-0">ID</span>
          <MonoCell className="min-w-0 flex-1 break-all text-[11.5px] text-[var(--admin-text-muted)]">
            {l.request_id}
          </MonoCell>
          <InlineCopy text={l.request_id} label="Copy request ID" />
        </div>

        {/* Failure callout — the first thing a reader wants on a failed row */}
        {(!ok || Boolean(l.error_message)) && (
          <section
            aria-label="Request error"
            className="rounded-lg border border-red-500/25 bg-red-500/[0.06] p-3"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex min-w-0 flex-wrap items-center gap-2">
                <AlertTriangle size={13} className="shrink-0 text-red-400" aria-hidden />
                <span className="text-[12px] font-semibold text-red-300">
                  Request failed · HTTP {l.status}
                </span>
                {l.error_code && (
                  <code className="max-w-full break-all rounded bg-red-500/10 px-1.5 py-0.5 font-mono text-[10.5px] text-red-200">
                    {l.error_code}
                  </code>
                )}
              </div>
              {l.error_message && <InlineCopy text={l.error_message} label="Copy error message" />}
            </div>
            {l.error_message && (
              <div className="mt-2">
                <CollapsibleText
                  text={l.error_message}
                  threshold={800}
                  className="text-red-200/90"
                />
              </div>
            )}
          </section>
        )}

        {/* Translation warnings */}
        {hasWarnings && (
          <section
            aria-label="Translation warnings"
            className="rounded-lg border border-amber-500/25 bg-amber-500/[0.06] p-3"
          >
            <div className="flex items-center gap-1.5 text-[12px] font-semibold text-amber-300">
              <AlertTriangle size={13} aria-hidden />
              Translation warnings ({l.translation_warnings.length})
            </div>
            <ul className="mt-1.5 list-disc space-y-1 pl-4 text-[11.5px] leading-relaxed text-amber-200/85">
              {l.translation_warnings.map((w, i) => (
                <li key={i} className="break-words">{w}</li>
              ))}
            </ul>
          </section>
        )}

        {/* Timing */}
        <DetailSection title="Timing & throughput" icon={<Gauge size={13} />}>
          <TimingWidget log={l} />
        </DetailSection>

        {/* Token usage */}
        <DetailSection title="Token usage" icon={<Layers size={13} />}>
          <TokenBreakdownWidget log={l} />
        </DetailSection>

        {/* Cost */}
        <DetailSection title="Cost" icon={<DollarSign size={13} />}>
          <CostWidget log={l} />
        </DetailSection>

        {/* Request & Response content */}
        <PromptResponseSection log={l} />

        {/* Request details */}
        <DetailSection title="Request details" icon={<Server size={13} />}>
          <div className="divide-y divide-[var(--admin-border)]">
            <DetailRow label="Virtual key">
              <span className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                <span>{l.key_alias || "—"}</span>
                {l.key_id && (
                  <span className="font-mono text-[10.5px] text-[var(--admin-text-dim)]">{l.key_id}</span>
                )}
              </span>
            </DetailRow>
            <DetailRow label="Provider">
              {l.provider ? (
                <>
                  <span className="font-mono text-[12px]">{l.provider}</span>
                  {l.provider_key_label && (
                    <span className="text-[var(--admin-text-muted)]"> / {l.provider_key_label}</span>
                  )}
                </>
              ) : (
                <span className="text-[var(--admin-text-dim)]">Not routed</span>
              )}
            </DetailRow>
            <DetailRow label="Surface">
              {l.surface || "—"} · {l.was_stream ? "streaming" : "buffered"}
            </DetailRow>
            <DetailRow label="Timestamp">
              <span title={new Date(l.ts * 1000).toISOString()}>{fmtDateTime(l.ts)}</span>
            </DetailRow>
          </div>
        </DetailSection>

        {/* Retry chain */}
        <DetailSection
          title="Retry chain"
          icon={<Repeat size={13} />}
          right={
            l.attempts.length > 0 ? (
              <Badge tone={ok ? "green" : "red"}>
                {l.attempts.length} attempt{l.attempts.length === 1 ? "" : "s"}
              </Badge>
            ) : undefined
          }
        >
          <RetryChain attempts={l.attempts} logStatus={l.status} />
        </DetailSection>
      </div>
    </>
  );
}

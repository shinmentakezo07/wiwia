// Proxy logs — internal gateway log stream with level filter chips (with
// count badges), expandable message rows, and a live SSE tail (on by default).

import { memo, useCallback, useMemo, useState } from "react";
import { AlertTriangle, ChevronDown, ChevronRight, Inbox, Terminal } from "lucide-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { getProxyLogs } from "@/api/client";
import { useAdminStream } from "@/api/stream";
import type { ProxyLogEntry } from "@/api/types";
import { Badge, Card, EmptyState, ErrorText, PageHeader, Spinner } from "@/components/ui";
import {
  LiveTail,
  LogRow,
  LogsFooter,
  LogsTable,
  LogsToolbar,
  LogTD,
  MonoCell,
  TimeAgo,
} from "./logs-shared";
import { useNow } from "@/lib/use-now";

const LEVELS = ["debug", "info", "warn", "error"] as const;
type Level = (typeof LEVELS)[number];
type LevelFilter = "all" | Level;

const LEVEL_TONE: Record<Level, "gray" | "blue" | "amber" | "red"> = {
  debug: "gray",
  info: "blue",
  warn: "amber",
  error: "red",
};

const ACTIVE_CHIP: Record<LevelFilter, string> = {
  all: "border-white/[0.14] bg-white/[0.08] text-[var(--admin-text)]",
  debug: "border-zinc-500/30 bg-zinc-500/15 text-zinc-300",
  info: "border-blue-500/30 bg-blue-500/[0.12] text-blue-300",
  warn: "border-amber-500/30 bg-amber-500/[0.12] text-amber-300",
  error: "border-red-500/30 bg-red-500/[0.12] text-red-300",
};

const IDLE_CHIP =
  "border-[var(--admin-border)] text-[var(--admin-text-dim)] transition-colors hover:bg-white/[0.03] hover:text-[var(--admin-text-muted)]";

/** Subtle left-border accent per level for visual scanning. */
const LEVEL_BAR: Record<Level, string> = {
  debug: "border-l-zinc-600/40",
  info: "border-l-blue-500/40",
  warn: "border-l-amber-500/40",
  error: "border-l-red-500/50",
};

const EMPTY: ProxyLogEntry[] = [];

/** Per-column classes, shared by each `<th>` and its `<td>`.
 *
 *  The message cell used to be capped at a flat 520px, which is a third wider
 *  than a 375px viewport: the row overflowed its card and the message was cut
 *  off at the edge with no scroll affordance. The cap now steps down with the
 *  viewport, and the request id — a debugging aid that the expanded row also
 *  shows — drops out below `sm`. */
const COL = {
  requestId: "hidden sm:table-cell",
} as const;

const HEAD = [
  { label: "Time" },
  { label: "Level" },
  { label: "Message" },
  { label: "Request ID", cls: COL.requestId },
];

/** Rows the table renders, newest first. The ring cache still holds its full
 *  ~500 so the level chips count every stored event, but re-rendering all of
 *  them on each live prepend stalls the page — RequestLogs applies the same
 *  250-row ceiling for the same reason. */
const MAX_ROWS = 250;

/** Identity for a proxy row that survives the live tail's prepend.
 *
 * `ts` is a float `time.time()` (microsecond resolution) so distinct events
 * never share one; `level`, `request_id` and `message` disambiguate the
 * pathological case and keep the key meaningful in a React list. The array
 * index is deliberately absent — it is exactly what the prepend invalidates. */
function proxyRowKey(l: ProxyLogEntry): string {
  return `${l.ts}:${l.level}:${l.request_id ?? ""}:${l.message}`;
}

function asProxyEntry(data: unknown): ProxyLogEntry | null {
  if (typeof data !== "object" || data === null) return null;
  const d = data as Record<string, unknown>;
  if (typeof d.ts !== "number" || typeof d.message !== "string") return null;
  const level = d.level;
  if (level !== "debug" && level !== "info" && level !== "warn" && level !== "error") return null;
  return data as ProxyLogEntry;
}

export function ProxyLogsPage() {
  const qc = useQueryClient();
  const [live, setLive] = useState(true); // live tail on by default for proxy logs
  const [level, setLevel] = useState<LevelFilter>("all");
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const now = useNow(10_000);

  const query = useQuery({
    queryKey: ["proxy-logs"],
    queryFn: async () => {
      const { logs } = await getProxyLogs();
      // Server already returns newest-first (reversed ring);
      // do NOT re-reverse — that was the root cause of stale/old logs display.
      return logs;
    },
    refetchInterval: 15_000,
  });

  const connected = useAdminStream("proxy.log", (data) => {
    if (!live) return;
    const evt = asProxyEntry(data);
    if (!evt) return;
    qc.setQueryData<ProxyLogEntry[]>(["proxy-logs"], (old) => {
      if (!old) return [evt];
      // Dedupe by composite key on the first few entries to avoid
      // prepending an event the poll already delivered.
      const recent = old.slice(0, 5);
      const dup = recent.some(
        (l) =>
          l.ts === evt.ts &&
          l.level === evt.level &&
          l.message === evt.message &&
          (l.request_id ?? "") === (evt.request_id ?? ""),
      );
      if (dup) return old;
      return [evt, ...old].slice(0, 500);
    });
  });

  const all = query.data ?? EMPTY;

  const filtered = useMemo(
    () => (level === "all" ? all : all.filter((l) => l.level === level)),
    [all, level],
  );

  // Cap the rendered rows (see MAX_ROWS). `filtered` stays complete so the
  // chips and the footer's total keep counting every stored event.
  const visible = useMemo(
    () => (filtered.length > MAX_ROWS ? filtered.slice(0, MAX_ROWS) : filtered),
    [filtered],
  );

  // Count per level for the filter chip badges.
  const levelCounts = useMemo(() => {
    const counts: Record<Level, number> = { debug: 0, info: 0, warn: 0, error: 0 };
    for (const l of all) counts[l.level]++;
    return counts;
  }, [all]);

  // Stable identity for the memoized rows below: pure functional setState,
  // so the deps list is empty by construction.
  const toggleExpand = useCallback(
    (key: string) =>
      setExpanded((prev) => {
        const next = new Set(prev);
        if (next.has(key)) next.delete(key);
        else next.add(key);
        return next;
      }),
    [],
  );

  const chipCls = (lv: LevelFilter) =>
    `h-7 rounded-full border px-3 text-xs font-medium transition-colors inline-flex items-center gap-1.5 ${
      level === lv ? ACTIVE_CHIP[lv] : IDLE_CHIP
    }`;

  return (
    <div>
      <PageHeader
        title="Proxy logs"
        subtitle="Internal gateway log stream, newest first"
        right={<LiveTail live={live} onToggle={setLive} connected={connected} />}
      />

      <LogsToolbar>
        <div className="flex flex-wrap items-center gap-1.5">
          {(["all", ...LEVELS] as LevelFilter[]).map((lv) => {
            const count = lv === "all" ? all.length : levelCounts[lv as Level];
            return (
              <button key={lv} type="button" className={chipCls(lv)} onClick={() => setLevel(lv)}>
                {lv}
                {count > 0 && (
                  <span
                    className={`rounded-full px-1.5 py-0.5 text-[10px] font-semibold tabular-nums ${
                      level === lv
                        ? "bg-white/[0.12] text-current"
                        : "bg-white/[0.04] text-[var(--admin-text-dim)]"
                    }`}
                  >
                    {count}
                  </span>
                )}
              </button>
            );
          })}
        </div>
      </LogsToolbar>

      {query.isLoading && (
        <div className="py-12">
          <Spinner />
        </div>
      )}
      {query.error && <ErrorText>{query.error.message}</ErrorText>}

      {!query.isLoading && !query.error && filtered.length === 0 && (
        <Card>
          <EmptyState>
            <span className="mb-2 flex justify-center text-[var(--admin-text-dim)] opacity-50">
              {all.length === 0 ? <Terminal size={20} aria-hidden /> : <Inbox size={20} aria-hidden />}
            </span>
            {all.length === 0 ? "No proxy events yet." : "No events at this level."}
          </EmptyState>
        </Card>
      )}

      {filtered.length > 0 && (
        <Card>
          <LogsTable
            className="admin-table-logs"
            head={HEAD.map((h) => h.label)}
            colClass={HEAD.map((h) => h.cls)}
            maxHeight={640}
          >
            {visible.map((l, i) => {
              // Stable identity, NOT the array index. The live tail PREPENDS
              // (`[evt, ...old]`), which shifts every index by one, so an
              // index-bearing key invalidated every stored key on every new
              // event — and with the repeated identical lines a proxy log
              // emits, the shifted key could match a *different* physical row,
              // re-attaching the panel to another event's detail (AUDIT #208).
              const key = proxyRowKey(l);
              const isOpen = expanded.has(key);
              const hasExtra = !!(l.request_id || l.message.length > 120);
              return (
                <ProxyRow
                  key={key}
                  log={l}
                  zebra={i}
                  isOpen={isOpen}
                  hasExtra={hasExtra}
                  nowMs={now}
                  rowKey={key}
                  onToggle={toggleExpand}
                />
              );
            })}
          </LogsTable>
        </Card>
      )}

      <div className="mt-2 px-1 font-mono text-[11px] text-[var(--admin-text-dim)]">
        <LogsFooter shown={visible.length} total={all.length} />
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// ProxyRow — a single proxy log row with optional expandable detail.
// ---------------------------------------------------------------------------

// memoized: the page re-renders on every poll and live prepend, and a row
// whose props are all unchanged skips that work. That is why onToggle is a
// stable useCallback taking the row key — an inline `() => toggleExpand(key)`
// built per row in the map would defeat the memo.
const ProxyRow = memo(function ProxyRow(props: {
  log: ProxyLogEntry;
  zebra: number;
  isOpen: boolean;
  hasExtra: boolean;
  nowMs: number;
  rowKey: string;
  onToggle: (key: string) => void;
}) {
  const { log: l, zebra, isOpen, hasExtra, nowMs, rowKey, onToggle } = props;
  return (
    <>
      <LogRow
        zebra={zebra}
        ariaLabel={`proxy log ${l.level}`}
        onClick={hasExtra ? () => onToggle(rowKey) : undefined}
      >
        {/* Level accent rides the first cell so the row has exactly one cell
            per header (the accent used to be its own unlabelled column). */}
        <TimeAgo ts={l.ts} nowMs={nowMs} className={`border-l-2 ${LEVEL_BAR[l.level]} pl-3`} />
        <LogTD>
          <Badge tone={LEVEL_TONE[l.level]}>{l.level}</Badge>
        </LogTD>
        <LogTD className="max-w-[180px] sm:max-w-[320px] lg:max-w-[520px]">
          <div className="flex items-start gap-1">
            {hasExtra && (
              <span
                className="mt-0.5 shrink-0 text-[var(--admin-text-dim)]"
                aria-hidden
              >
                {isOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
              </span>
            )}
            <div className={`truncate ${l.level === "error" ? "text-red-300" : ""}`} title={l.message}>
              {l.message.replace(/\s+/g, " ").trim()}
            </div>
          </div>
        </LogTD>
        <LogTD className={COL.requestId}>
          {l.request_id ? (
            <MonoCell className="text-[var(--admin-text-dim)]">{l.request_id}</MonoCell>
          ) : (
            <span className="font-mono text-[var(--admin-text-dim)]">—</span>
          )}
        </LogTD>
      </LogRow>
      {isOpen && hasExtra && (
        <tr className={`bg-white/[0.02] ${zebra % 2 === 1 ? "bg-white/[0.012]" : ""}`}>
          <LogTD colSpan={4} className="py-3 pl-8">
            <div className="space-y-2">
              {l.message.length > 120 && (
                <div>
                  <span className="admin-label mb-1 block">Full message</span>
                  <pre className="whitespace-pre-wrap break-words rounded-lg border border-[var(--admin-border)] bg-black/30 p-3 font-mono text-[12px] leading-relaxed text-[var(--admin-text-muted)]">
                    {l.message}
                  </pre>
                </div>
              )}
              {l.request_id && (
                <div className="flex items-center gap-2">
                  <span className="admin-label">Request ID</span>
                  <MonoCell className="text-[var(--admin-text-muted)]">{l.request_id}</MonoCell>
                </div>
              )}
              {l.level === "error" && (
                <div className="flex items-center gap-1.5 text-[12px] text-red-400">
                  <AlertTriangle size={12} />
                  Error level event
                </div>
              )}
            </div>
          </LogTD>
        </tr>
      )}
    </>
  );
});

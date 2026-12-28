// Usage — range-filtered totals, TPS trend, token-share donut, live pulse
// meter, latency profile, group-by summary, and a sortable per-request table
// with a totals footer.

import { useEffect, useMemo, useState } from "react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import {
  Activity,
  ArrowDownToLine,
  ArrowUpFromLine,
  Brain,
  ChevronLeft,
  ChevronRight,
  DollarSign,
  Download,
  Gauge,
  KeyRound,
  Percent,
  PieChart as PieChartIcon,
  Server,
  Timer,
  X,
  RefreshCw,
  Zap,
} from "lucide-react";
import {
  Area,
  AreaChart,
  Bar,
  BarChart,
  CartesianGrid,
  Cell,
  Pie,
  PieChart,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import { getAllRequestLogs, getOverview, getRequestLogs, getTimeseries } from "@/api/client";
import { downloadBlob } from "@/api/backup";
import { useLiveInvalidation } from "@/api/stream";
import type { RequestLogEntry, TpsBucket } from "@/api/types";
import {
  Alert,
  Badge,
  Button,
  Card,
  CardHeader,
  EmptyState,
  ErrorText,
  LiveBadge,
  PageHeader,
  Select,
  SortHeader,
  StatCard,
  Table,
  TD,
  SectionHeading,
} from "@/components/ui";
import {
  fmtDateTime,
  fmtInt,
  fmtPct,
  fmtTime,
  fmtTokens,
  fmtUsd,
  groupBy,
  mean,
} from "@/lib/format";
import { logsToCsv, mergeLogs } from "@/lib/csv";
import { scrollMainToTop } from "@/lib/scroll";
import { ImportCsvButton, ImportedCsvNotice } from "@/components/ImportedLogsCsv";
import { useImportedCsv } from "@/components/imported-csv-hooks";
import { deltaVsPrevHour, hourlySeries } from "@/lib/dashboard-metrics";
import {
  GaugeRing,
  LatencyRibbon,
  LivePulseMeter,
  ShareBars,
  StatusMix,
  TokenRibbon,
  VisualCard,
} from "@/components/console-visuals";
import { latencyProfile, statusSlices } from "@/lib/console-stats";
import type { PulseEvent, ShareRow } from "@/components/console-visuals";

const PIE_COLORS = ["#3b82f6", "#199e70", "#a855f7", "#c98500"];

const RANGE_OPTIONS = [
  { value: "15", label: "Last 15 min" },
  { value: "60", label: "Last hour" },
  { value: "360", label: "Last 6 hours" },
  { value: "1440", label: "Last 24 hours" },
  { value: "10080", label: "Last 7 days" },
  { value: "43200", label: "Last 30 days" },
  { value: "0", label: "All time" },
];

const RANGE_STORAGE_KEY = "wiwi.usage.range";


function loadStoredRange(): number {
  try {
    const raw = localStorage.getItem(RANGE_STORAGE_KEY);
    if (raw == null) return 60;
    const v = Number(raw);
    return Number.isFinite(v) && RANGE_OPTIONS.some((o) => Number(o.value) === v)
      ? v
      : 60;
  } catch {
    return 60;
  }
}

type GroupDim = "model" | "key" | "provider";
type SortDir = "asc" | "desc";
type SortKey =
  | "time"
  | "key"
  | "model"
  | "provider"
  | "status"
  | "tok_in"
  | "cached"
  | "reasoning"
  | "out"
  | "tps"
  | "ttft"
  | "latency"
  | "cost";

/** Column index of each sortable column within the table's `head` array, so the
 *  active one can carry `aria-sort` on its `<th>`. Every column here is
 *  sortable, so this is simply the declaration order. */
const USAGE_SORT_COLUMNS: SortKey[] = [
  "time",
  "key",
  "model",
  "provider",
  "status",
  "tok_in",
  "cached",
  "reasoning",
  "out",
  "tps",
  "ttft",
  "latency",
  "cost",
];

interface UsageTotals {
  requests: number;
  errors: number;
  tokIn: number;
  tokCached: number;
  tokReasoning: number;
  tokOut: number;
  cost: number;
  avgTps: number;
  cacheHits: number;
  cacheSavings: number;
}

interface GroupRow {
  name: string;
  requests: number;
  tokens: number;
  cost: number;
  avgTps: number;
  errs: number;
}

interface ShareSlice {
  name: string;
  value: number;
  color: string;
}

type LatencyMetric = "ttft" | "total";

const LATENCY_BUCKETS = [
  { label: "<100", lo: 0, hi: 100 },
  { label: "100–250", lo: 100, hi: 250 },
  { label: "250–500", lo: 250, hi: 500 },
  { label: "500–1K", lo: 500, hi: 1000 },
  { label: "1K–2K", lo: 1000, hi: 2000 },
  { label: "2K–4K", lo: 2000, hi: 4000 },
  { label: "4K+", lo: 4000, hi: Number.POSITIVE_INFINITY },
] as const;

const LATENCY_COLORS: Record<LatencyMetric, string> = {
  ttft: "#3b82f6",
  total: "#a855f7",
};

interface LatencyBucket {
  label: string;
  count: number;
}

function latencyBuckets(
  logs: RequestLogEntry[],
  metric: LatencyMetric,
): LatencyBucket[] {
  return LATENCY_BUCKETS.map((b) => ({
    label: b.label,
    count: logs.filter((l) => {
      const v = metric === "ttft" ? l.ttft_ms : l.latency_ms;
      return v > 0 && v >= b.lo && v < b.hi;
    }).length,
  }));
}

/** Rows inside the selected range, judged by this client's own clock.
 *
 *  The server applies the same window (`minutes=range`); comparing here as
 *  well is what makes the boundary independent of when a response happened to
 *  be built, and covers the placeholderData window right after a range switch,
 *  when the held rows may belong to a wider range than the one now selected. */
function inRange(logs: RequestLogEntry[], minutes: number): RequestLogEntry[] {
  if (minutes === 0) return logs; // all-time: no cutoff
  const cutoff = Math.floor(Date.now() / 1000) - minutes * 60;
  return logs.filter((l) => l.ts >= cutoff);
}

/** Rows in the table's current sort order.
 *
 *  Shared by the rendered table and the CSV export, so a file downloaded from
 *  a sorted view comes out in that order instead of in a second convention
 *  invented by the exporter. */
function sortRows(rows: RequestLogEntry[], key: SortKey, dir: SortDir): RequestLogEntry[] {
  const out = [...rows];
  out.sort((a, b) => {
    const va = sortValue(a, key);
    const vb = sortValue(b, key);
    const cmp =
      typeof va === "number" && typeof vb === "number"
        ? va - vb
        : String(va).localeCompare(String(vb));
    return dir === "asc" ? cmp : -cmp;
  });
  return out;
}

function groupKeyOf(l: RequestLogEntry, dim: GroupDim): string {
  if (dim === "model") return l.model_group;
  if (dim === "key") return l.key_alias;
  return l.provider;
}

function statusTone(status: number): "green" | "amber" | "red" {
  if (status < 400) return "green";
  if (status < 500) return "amber";
  return "red";
}

function sortValue(l: RequestLogEntry, k: SortKey): number | string {
  switch (k) {
    case "time":
      return l.ts;
    case "key":
      return l.key_alias;
    case "model":
      return l.model_group;
    case "provider":
      return l.provider;
    case "status":
      return l.status;
    case "tok_in":
      return l.tok_in;
    case "cached":
      return l.tok_cached;
    case "reasoning":
      return l.tok_reasoning;
    case "out":
      return l.tok_out;
    case "tps":
      return l.tps;
    case "ttft":
      return l.ttft_ms;
    case "latency":
      return l.latency_ms;
    case "cost":
      return l.cost;
  }
}

function ChartTooltip(props: {
  active?: boolean;
  label?: string | number;
  payload?: Array<{ name?: string; value?: number | string; color?: string }>;
  fmt?: (v: number) => string;
}) {
  if (!props.active || !props.payload?.length) return null;
  return (
    <div className="admin-chart-tooltip">
      <div className="mb-1 text-[11px] text-[var(--admin-text-muted)]">{props.label}</div>
      {props.payload.map((p, i) => (
        <div key={i} className="flex items-center gap-2 leading-5">
          <span className="h-0.5 w-3 rounded" style={{ backgroundColor: p.color }} />
          <span className="tt-value">
            {props.fmt ? props.fmt(Number(p.value)) : String(p.value)}
          </span>
          <span className="tt-series">{p.name}</span>
        </div>
      ))}
    </div>
  );
}

const NOW_MS_FN = () => Date.now();

export function UsagePage() {
  const [range, setRange] = useState<number>(loadStoredRange);
  const [groupDim, setGroupDim] = useState<GroupDim>("model");
  const [sortKey, setSortKey] = useState<SortKey>("time");
  const [sortDir, setSortDir] = useState<SortDir>("desc");
  const [latencyMetric, setLatencyMetric] = useState<LatencyMetric>("ttft");
  const [filterGroup, setFilterGroup] = useState<{ dim: GroupDim; name: string } | null>(null);
  const [exporting, setExporting] = useState(false);
  const [exportNote, setExportNote] = useState<string | null>(null);
  const importedCsv = useImportedCsv();

  useEffect(() => {
    try {
      localStorage.setItem(RANGE_STORAGE_KEY, String(range));
    } catch {
      // localStorage may be unavailable (private mode); in-memory state still works
    }
  }, [range]);

  const overviewQuery = useQuery({
    queryKey: ["overview", range],
    queryFn: () => getOverview(range),
    refetchInterval: 30_000,
  });
  const tpsQuery = useQuery({
    queryKey: ["tps-ts", range],
    queryFn: () => getTimeseries("tps", range),
    refetchInterval: 30_000,
  });
  const logsQuery = useQuery({
    // Keyed by range: the server applies the window, so a different range is a
    // different request/result. keepPreviousData holds the old rows while the
    // new window loads, so switching range does not flash the page empty.
    queryKey: ["usage-logs", range],
    queryFn: () => getRequestLogs({ minutes: range }),
    placeholderData: keepPreviousData,
    refetchInterval: 15_000,
  });

  // Live SSE invalidation: refresh all three queries immediately when a new
  // request lands, instead of waiting up to 15s for the next poll.
  const connected = useLiveInvalidation(["overview", "tps-ts", "usage-logs"]);

  // Rows picked from an exported CSV, merged into the fetched log before any
  // filter runs, so every breakdown below them sees the same set. The range
  // window applies to imported rows too — hence `importedScopeNote` below, which
  // says how many the window hides instead of letting the count surprise them.
  const serverLogs = useMemo(
    () => mergeLogs(logsQuery.data?.logs ?? [], importedCsv.rows),
    [logsQuery.data, importedCsv.rows],
  );

  // Range-scoped by the same helper the export uses — see `inRange` for why the
  // client re-checks a window the server already applied.
  const allLogs = useMemo(() => inRange(serverLogs, range), [serverLogs, range]);

  // How much of an import the selected range is hiding. Imported history is
  // usually older than a 15–60 min window, and a table that stays empty after a
  // successful import reads as a broken import rather than as a filter.
  const importedScopeNote = useMemo(() => {
    if (importedCsv.rows.length === 0 || range === 0) return null;
    const hidden = importedCsv.rows.length - inRange(importedCsv.rows, range).length;
    if (hidden === 0) return null;
    const label = RANGE_OPTIONS.find((o) => o.value === String(range))?.label ?? `${range} min`;
    return `${fmtInt(hidden)} of them fall outside “${label}” — widen the range to see the rest.`;
  }, [importedCsv.rows, range]);

  // The grouped summary is computed from the unfiltered set (it is the filter
  // control surface); everything else uses this filtered view.
  const logs = useMemo(() => {
    if (!filterGroup) return allLogs;
    return allLogs.filter((l) => groupKeyOf(l, filterGroup.dim) === filterGroup.name);
  }, [allLogs, filterGroup]);

  const mkPoints = useMemo(
    () => (vOf: (l: RequestLogEntry) => number) =>
      logs.map((l) => ({ t: l.ts, v: vOf(l) })),
    [logs],
  );

  const totals = useMemo<UsageTotals>(() => {
    const tpsValues: number[] = [];
    const t: UsageTotals = {
      requests: logs.length,
      errors: 0,
      tokIn: 0,
      tokCached: 0,
      tokReasoning: 0,
      tokOut: 0,
      cost: 0,
      avgTps: 0,
      cacheHits: 0,
      cacheSavings: 0,
    };
    for (const l of logs) {
      t.tokIn += l.tok_in;
      t.tokCached += l.tok_cached;
      t.tokReasoning += l.tok_reasoning;
      t.tokOut += l.tok_out;
      t.cost += l.cost;
      t.cacheSavings += l.cache_savings;
      if (l.cache_hit) t.cacheHits += 1;
      if (l.status >= 400) t.errors += 1;
      if (l.tps > 0) tpsValues.push(l.tps);
    }
    t.avgTps = mean(tpsValues);
    return t;
  }, [logs]);

  const sorted = useMemo(
    () => sortRows(logs, sortKey, sortDir),
    [logs, sortKey, sortDir],
  );

  // Render at most `visible` rows. A 24h window on a busy gateway is tens of
  // thousands of requests, and every row is ~15 DOM nodes: at 9k rows the
  // table alone is ~136k nodes and the page visibly stalls on each sort,
  // filter and poll. The aggregates above still use the full `sorted` set, so
  // the numbers are unaffected — only the row list is paged.
  const REQ_PAGE_SIZE = 10;
  const [reqPage, setReqPage] = useState(0);
  useEffect(() => {
    setReqPage(0);
  }, [range, sortKey, sortDir, filterGroup]);
  const reqPageCount = Math.max(1, Math.ceil(sorted.length / REQ_PAGE_SIZE));
  const safeReqPage = Math.min(reqPage, reqPageCount - 1);
  const visibleRows = useMemo(
    () => sorted.slice(safeReqPage * REQ_PAGE_SIZE, safeReqPage * REQ_PAGE_SIZE + REQ_PAGE_SIZE),
    [sorted, safeReqPage],
  );

  /** Download every row the table is scoped to — the selected range and the
   *  active drill-down, in the current sort order.
   *
   *  Deliberately not `visibleRows`: the table renders 250 rows at a time and
   *  the query behind it holds one page, so exporting what is rendered would
   *  hand back a fraction of the window under a filename that implies all of
   *  it. The walk pages the log server-side instead. */
  const exportCsv = async () => {
    setExporting(true);
    setExportNote(null);
    try {
      const { logs: fetched, truncated } = await getAllRequestLogs(
        range === 0 ? undefined : { minutes: range },
      );
      // Imported rows are part of what this view shows, so they are part of
      // what it hands back: an Import → Export round trip that quietly dropped
      // them would be worse than no export at all.
      const all = mergeLogs(fetched, importedCsv.rows);
      const scoped = filterGroup
        ? inRange(all, range).filter(
            (l) => groupKeyOf(l, filterGroup.dim) === filterGroup.name,
          )
        : inRange(all, range);
      const rows = sortRows(scoped, sortKey, sortDir);
      downloadBlob(
        `wiwi-usage-${range === 0 ? "all-time" : `${range}m`}-${Date.now()}.csv`,
        new Blob([logsToCsv(rows)], { type: "text/csv;charset=utf-8" }),
      );
      if (truncated) {
        setExportNote(
          `Exported ${fmtInt(rows.length)} rows — this gateway holds more than one ` +
          `export loads, so the file is partial. Narrow the range to get the rest.`,
        );
      }
    } catch (e) {
      setExportNote(`Export failed: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setExporting(false);
    }
  };

  const groupRows = useMemo<GroupRow[]>(() => {
    const rows: GroupRow[] = [];
    for (const [name, rs] of groupBy(allLogs, (l) => groupKeyOf(l, groupDim))) {
      rows.push({
        name,
        requests: rs.length,
        tokens: rs.reduce((a, r) => a + r.tok_in + r.tok_cached + r.tok_reasoning + r.tok_out, 0),
        cost: rs.reduce((a, r) => a + r.cost, 0),
        avgTps: mean(rs.filter((r) => r.tps > 0).map((r) => r.tps)),
        errs: rs.filter((r) => r.status >= 400).length,
      });
    }
    return rows.sort((a, b) => b.requests - a.requests);
  }, [allLogs, groupDim]);

  // Grouped summary is paged (5 rows per page) so a long tail of models/keys
  // doesn't push the request log off-screen.
  const GROUP_PAGE_SIZE = 5;
  const [groupPage, setGroupPage] = useState(0);
  const groupPageCount = Math.max(1, Math.ceil(groupRows.length / GROUP_PAGE_SIZE));
  // Clamp rather than reset in an effect: the row set shrinks when the range
  // changes, and a stale page index would otherwise render an empty table.
  const safeGroupPage = Math.min(groupPage, groupPageCount - 1);
  const pagedGroupRows = groupRows.slice(
    safeGroupPage * GROUP_PAGE_SIZE,
    safeGroupPage * GROUP_PAGE_SIZE + GROUP_PAGE_SIZE,
  );

  const [hoveredSlice, setHoveredSlice] = useState<number | null>(null);

  const tpsBuckets = useMemo<TpsBucket[]>(
    () => (tpsQuery.data?.buckets ?? []) as TpsBucket[],
    [tpsQuery.data],
  );

  const o = overviewQuery.data;

  // Display totals prefer the DB-backed overview (real COUNT(*)/SUM) so the
  // page never lies when more than `limit` rows were requested. The per-row
  // totals are a fallback while the overview is still loading.
  const requests = o?.requests ?? totals.requests;
  const errors = o?.errors ?? totals.errors;
  const cacheHits = o?.cache_hits ?? totals.cacheHits;
  const cost = o?.cost ?? totals.cost;
  const cacheSavings = o?.cache_savings ?? totals.cacheSavings;
  const tokIn = o?.tok_in ?? totals.tokIn;
  const tokCached = o?.tok_cached ?? totals.tokCached;
  const tokReasoning = o?.tok_reasoning ?? totals.tokReasoning;
  const tokOut = o?.tok_out ?? totals.tokOut;
  const avgTps = o?.tps_avg ?? totals.avgTps;
  const totalTokens = tokIn + tokCached + tokReasoning + tokOut;

  const share = useMemo<ShareSlice[]>(
    () =>
      [
        { name: "input", value: tokIn, color: PIE_COLORS[0] },
        { name: "cached", value: tokCached, color: PIE_COLORS[1] },
        { name: "reasoning", value: tokReasoning, color: PIE_COLORS[2] },
        { name: "output", value: tokOut, color: PIE_COLORS[3] },
      ].filter((s) => s.value > 0),
    [tokIn, tokCached, tokReasoning, tokOut],
  );

  const latBuckets = useMemo(
    () => latencyBuckets(logs, latencyMetric),
    [logs, latencyMetric],
  );

  // prev-hour deltas + sparklines (same approach as Dashboard)
  const nowMs = NOW_MS_FN();
  const hourCut = nowMs - 3_600_000;
  const hourPrevStart = nowMs - 7_200_000;
  const sumIn = (pts: Array<{ t: number; v: number }>, lo: number, hi: number) =>
    pts.filter((p) => p.t * 1000 >= lo && p.t * 1000 < hi).reduce((a, p) => a + p.v, 0);

  const reqPts = mkPoints(() => 1);
  const costPts = mkPoints((l) => l.cost);
  const errPts = mkPoints((l) => (l.status >= 400 ? 1 : 0));
  const outPts = mkPoints((l) => l.tok_out);
  const cachedPts = mkPoints((l) => l.tok_cached);
  const reasonPts = mkPoints((l) => l.tok_reasoning);
  const inPts = mkPoints((l) => l.tok_in);
  const tpsPts = mkPoints((l) => l.tps);

  const reqDelta = deltaVsPrevHour(
    sumIn(reqPts, hourCut, Number.POSITIVE_INFINITY),
    sumIn(reqPts, hourPrevStart, hourCut),
  );
  const costDelta = deltaVsPrevHour(
    sumIn(costPts, hourCut, Number.POSITIVE_INFINITY),
    sumIn(costPts, hourPrevStart, hourCut),
  );
  const errDelta = deltaVsPrevHour(
    sumIn(errPts, hourCut, Number.POSITIVE_INFINITY),
    sumIn(errPts, hourPrevStart, hourCut),
  );
  const inDelta = deltaVsPrevHour(
    sumIn(inPts, hourCut, Number.POSITIVE_INFINITY),
    sumIn(inPts, hourPrevStart, hourCut),
  );
  const outDelta = deltaVsPrevHour(
    sumIn(outPts, hourCut, Number.POSITIVE_INFINITY),
    sumIn(outPts, hourPrevStart, hourCut),
  );

  const hasTraffic = requests > 0;
  const cacheHitRate = hasTraffic ? cacheHits / requests : 0;
  const errorRate = hasTraffic ? errors / requests : 0;

  const onSort = (k: SortKey) => {
    if (k === sortKey) setSortDir((d) => (d === "asc" ? "desc" : "asc"));
    else {
      setSortKey(k);
      setSortDir("desc");
    }
  };

  const toggleGroupFilter = (name: string) => {
    setFilterGroup((cur) =>
      cur && cur.dim === groupDim && cur.name === name ? null : { dim: groupDim, name },
    );
  };

  const onGroupDimChange = (v: string) => {
    setGroupDim(v as GroupDim);
    setFilterGroup(null);
    setGroupPage(0);
  };

  // Manual refresh alongside the 10–15s polls and the live SSE invalidation:
  // refetches all three queries so the whole page (overview + TPS + logs)
  // moves to fresh data at once.
  const refreshAll = () => {
    void overviewQuery.refetch();
    void tpsQuery.refetch();
    void logsQuery.refetch();
  };

  const maxGroupReqs = Math.max(1, ...groupRows.map((r) => r.requests));
  const latColor = LATENCY_COLORS[latencyMetric];
  const hasLatency = latBuckets.some((b) => b.count > 0);

  // ── Visual breakdowns (share bars, ribbons, gauges) ─────────────────────
  const tokenParts = useMemo(
    () => [
      { label: "input", value: tokIn, color: PIE_COLORS[0] },
      { label: "cached", value: tokCached, color: PIE_COLORS[1] },
      { label: "reasoning", value: tokReasoning, color: PIE_COLORS[2] },
      { label: "output", value: tokOut, color: PIE_COLORS[3] },
    ],
    [tokIn, tokCached, tokReasoning, tokOut],
  );

  // `logs` is already range-filtered, so the strip matches the headline stats
  // (the overview values flow through `requests/errors/cache_hits` above).
  const statusMix = useMemo(() => statusSlices(logs.map((l) => l.status)), [logs]);

  const modelRows = useMemo<ShareRow[]>(
    () =>
      Array.from(groupBy(allLogs, (l) => l.model_group))
        .map(([name, rs]) => ({
          name,
          value: rs.length,
          display: `${fmtInt(rs.length)} req`,
          sub: fmtUsd(rs.reduce((a, r) => a + r.cost, 0)),
        }))
        .sort((a, b) => b.value - a.value),
    [allLogs],
  );

  const keyRows = useMemo<ShareRow[]>(
    () =>
      Array.from(groupBy(allLogs, (l) => l.key_alias || "(none)"))
        .map(([name, rs]) => ({
          name,
          value: rs.reduce((a, r) => a + r.cost, 0),
          display: fmtUsd(rs.reduce((a, r) => a + r.cost, 0)),
          sub: `${fmtInt(rs.length)} req`,
        }))
        .sort((a, b) => b.value - a.value),
    [allLogs],
  );

  const providerRows = useMemo<ShareRow[]>(
    () =>
      Array.from(groupBy(allLogs, (l) => l.provider))
        .map(([name, rs]) => ({
          name,
          value: rs.length,
          display: `${fmtInt(rs.length)} req`,
          sub: `${fmtPct(rs.filter((r) => r.status >= 400).length / rs.length)} err`,
        }))
        .sort((a, b) => b.value - a.value),
    [allLogs],
  );

  const ttftProfile = useMemo(() => latencyProfile(logs.map((l) => l.ttft_ms)), [logs]);
  const streamingShare = logs.length ? logs.filter((l) => l.was_stream).length / logs.length : 0;

  // Pulse meter: the trailing minute of the poll window. Live SSE events land
  // on the Dashboard's ring; here the poll window (10–15s) is the freshest
  // source, which is enough for minute-scale ranges.
  const pulseEvents = useMemo<PulseEvent[]>(() => {
    const nowSec = Math.floor(Date.now() / 1000);
    return logs
      .filter((l) => l.ts >= nowSec - 60)
      .map((l) => ({ ts: l.ts, failed: l.status >= 400 }));
  }, [logs]);

  return (
    <div className={`admin-dash${overviewQuery.isFetching && overviewQuery.data ? " is-refetching" : ""}`}>
      <PageHeader
        title="Usage"
        subtitle={o ? `Per-request detail · ${o.window_minutes === 0 ? 'all time' : `last ${o.window_minutes} min`}` : "Per-request usage detail"}
        right={
          <div className="flex flex-wrap items-center gap-2">
            <LiveBadge connected={connected} />
            <Button
              variant="ghost"
              className="min-h-11 sm:min-h-0"
              onClick={refreshAll}
              aria-label="Refresh usage data"
            >
              <RefreshCw
                size={14}
                className={
                  overviewQuery.isFetching || logsQuery.isFetching ? "animate-spin" : ""
                }
              />{" "}
              Refresh
            </Button>
            {filterGroup && (
              <span className="admin-badge admin-badge-violet">
                {filterGroup.dim}: {filterGroup.name}
                <button
                  type="button"
                  onClick={() => setFilterGroup(null)}
                  className="ml-0.5 -mr-0.5 rounded p-0.5 transition-colors hover:bg-white/10"
                  aria-label="Clear group filter"
                >
                  <X size={11} />
                </button>
              </span>
            )}
            <Select
              value={String(range)}
              onChange={(v) => setRange(Number(v))}
              options={RANGE_OPTIONS}
              aria-label="Time range"
            />
            <Button onClick={exportCsv} disabled={exporting || sorted.length === 0}>
              <Download size={14} /> {exporting ? "Preparing…" : "Export CSV"}
            </Button>
            <ImportCsvButton csv={importedCsv} />
          </div>
        }
      />

      {logsQuery.error && <ErrorText>{logsQuery.error.message}</ErrorText>}

      {exportNote && (
        <Alert tone="warning" onDismiss={() => setExportNote(null)}>
          {exportNote}
        </Alert>
      )}

      <ImportedCsvNotice csv={importedCsv} scopeNote={importedScopeNote} />

      {/* Hero row: 4 featured stat cards with icons, sparklines, deltas */}
      <div className="admin-stagger admin-kpi-band is-hero grid-cols-2 lg:grid-cols-4">
        <StatCard
          featured
          icon={Activity}
          tone="brand"
          label="requests"
          value={fmtInt(requests)}
          numeric={requests}
          format={fmtInt}
          sub={o ? `error rate ${fmtPct(o.error_rate)}` : `${fmtInt(errors)} errors`}
          spark={hourlySeries(reqPts, nowMs)}
          delta={reqDelta}
          deltaGoodDir="up"
          waiting={!hasTraffic}
        />
        <StatCard
          featured
          icon={DollarSign}
          label="spend"
          value={fmtUsd(cost)}
          numeric={cost}
          format={fmtUsd}
          sub={`saved ${fmtUsd(cacheSavings)}`}
          spark={hourlySeries(costPts, nowMs)}
          delta={costDelta}
          waiting={!hasTraffic}
        />
        <StatCard
          featured
          icon={Percent}
          tone={cacheHitRate > 0.1 ? "success" : "default"}
          label="cache hit rate"
          value={fmtPct(cacheHitRate)}
          numeric={cacheHitRate}
          format={fmtPct}
          sub={`${fmtInt(cacheHits)} of ${fmtInt(requests)}`}
          spark={hourlySeries(cachedPts, nowMs)}
          waiting={!hasTraffic}
        />
        <StatCard
          featured
          icon={Gauge}
          label="avg output tok/s"
          value={avgTps.toFixed(1)}
          numeric={avgTps}
          format={(v) => v.toFixed(1)}
          sub={
            o
              ? `p95 ${o.tps_p95.toFixed(1)}${
                  typeof o.tps_sample_ratio === "number"
                    ? ` · ${Math.round(o.tps_sample_ratio * 100)}% of requests`
                    : " · streaming only"
                }`
              : undefined
          }
          spark={hourlySeries(tpsPts, nowMs)}
          waiting={!hasTraffic}
        />
      </div>

      {/* Secondary stat row: token breakdown, each tile showing its share of
          the window's total tokens via an inline progress bar */}
      <div className="admin-kpi-band is-secondary grid-cols-2 sm:grid-cols-3 xl:grid-cols-6">
        <StatCard
          icon={ArrowDownToLine}
          label="tokens in"
          value={fmtTokens(tokIn)}
          numeric={tokIn}
          format={fmtTokens}
          spark={hourlySeries(inPts, nowMs)}
          delta={inDelta}
          deltaGoodDir="up"
          waiting={!hasTraffic}
          progress={{ value: totalTokens > 0 ? tokIn / totalTokens : 0, color: "bg-blue-400" }}
          progressRight={totalTokens > 0 ? fmtPct(tokIn / totalTokens) : undefined}
        />
        <StatCard
          icon={Zap}
          tone={tokCached > 0 ? "success" : "default"}
          label="cached"
          value={fmtTokens(tokCached)}
          numeric={tokCached}
          format={fmtTokens}
          sub={`${fmtInt(cacheHits)} hits`}
          spark={hourlySeries(cachedPts, nowMs)}
          waiting={!hasTraffic}
          progress={{ value: totalTokens > 0 ? tokCached / totalTokens : 0, color: "bg-emerald-400" }}
          progressRight={totalTokens > 0 ? fmtPct(tokCached / totalTokens) : undefined}
        />
        <StatCard
          icon={Brain}
          label="reasoning"
          value={fmtTokens(tokReasoning)}
          numeric={tokReasoning}
          format={fmtTokens}
          spark={hourlySeries(reasonPts, nowMs)}
          waiting={!hasTraffic}
          progress={{ value: totalTokens > 0 ? tokReasoning / totalTokens : 0, color: "bg-violet-400" }}
          progressRight={totalTokens > 0 ? fmtPct(tokReasoning / totalTokens) : undefined}
        />
        <StatCard
          icon={ArrowUpFromLine}
          label="output"
          value={fmtTokens(tokOut)}
          numeric={tokOut}
          format={fmtTokens}
          spark={hourlySeries(outPts, nowMs)}
          delta={outDelta}
          deltaGoodDir="up"
          waiting={!hasTraffic}
          progress={{ value: totalTokens > 0 ? tokOut / totalTokens : 0, color: "bg-purple-400" }}
          progressRight={totalTokens > 0 ? fmtPct(tokOut / totalTokens) : undefined}
        />
        <StatCard
          icon={Activity}
          tone={errorRate > 0.05 ? "danger" : "success"}
          label="errors"
          value={fmtInt(errors)}
          numeric={errors}
          format={fmtInt}
          sub={fmtPct(errorRate)}
          spark={hourlySeries(errPts, nowMs)}
          delta={errDelta}
          waiting={!hasTraffic}
          progress={{ value: errorRate }}
        />
        <StatCard
          icon={Gauge}
          label="total tokens"
          value={fmtTokens(totalTokens)}
          numeric={totalTokens}
          format={fmtTokens}
          waiting={!hasTraffic}
          strip={[
            { label: "input", value: totalTokens > 0 ? tokIn / totalTokens : 0, color: PIE_COLORS[0] },
            { label: "cached", value: totalTokens > 0 ? tokCached / totalTokens : 0, color: PIE_COLORS[1] },
            { label: "reasoning", value: totalTokens > 0 ? tokReasoning / totalTokens : 0, color: PIE_COLORS[2] },
            { label: "output", value: totalTokens > 0 ? tokOut / totalTokens : 0, color: PIE_COLORS[3] },
          ]}
        />
      </div>

      {/* Live pulse + gauges */}
      <SectionHeading label="Live" hint="trailing minute of the poll window" />
      <div className="grid gap-4 xl:grid-cols-5">
        <VisualCard
          title="live pulse"
          subtitle="requests per 2s · last 60s"
          icon={Activity}
          className="xl:col-span-3"
          right={
            <span className="admin-live-badge">
              <span
                className={
                  connected ? "admin-pulse-dot" : "h-1.5 w-1.5 rounded-full bg-zinc-600"
                }
              />
              {connected ? "streaming" : "offline"}
            </span>
          }
        >
          <LivePulseMeter
            events={pulseEvents}
            connected={connected}
            seconds={60}
            slotSeconds={2}
          />
        </VisualCard>

        <VisualCard
          title="window gauges"
          subtitle="share of traffic"
          icon={Gauge}
          className="xl:col-span-2"
        >
          <div className="flex flex-wrap items-stretch justify-center divide-x divide-[var(--admin-border)] max-sm:grid max-sm:grid-cols-1 max-sm:divide-x-0 max-sm:divide-y">
            <GaugeRing
              value={cacheHitRate}
              label="cache hit"
              center={fmtPct(cacheHitRate)}
              sub={`${fmtInt(cacheHits)} hits`}
              color="var(--admin-success)"
              icon={Zap}
              size={112}
              className="flex-1 basis-[calc(33.333%-1rem)] min-w-0"
            />
            <GaugeRing
              value={streamingShare}
              label="streamed"
              center={fmtPct(streamingShare)}
              sub={`${fmtInt(requests)} requests`}
              color="var(--admin-accent-purple)"
              icon={Percent}
              size={112}
              className="flex-1 basis-[calc(33.333%-1rem)] min-w-0"
            />
            <GaugeRing
              value={errorRate}
              label="errors"
              center={fmtPct(errorRate)}
              sub={errors > 0 ? `${fmtInt(errors)} failed` : "all clear"}
              color={errorRate > 0.05 ? "var(--admin-danger)" : "var(--admin-success)"}
              icon={Activity}
              size={112}
              className="flex-1 basis-[calc(33.333%-1rem)] min-w-0"
            />
          </div>
        </VisualCard>
      </div>

      {/* Breakdowns: token mix, status mix, ttft profile */}
      <SectionHeading label="Breakdown" hint="where tokens and time go" />
      <div className="grid gap-4 xl:grid-cols-3">
        <VisualCard title="token mix" subtitle="share of total tokens" icon={PieChartIcon}>
          <TokenRibbon parts={tokenParts} total={totalTokens} />
        </VisualCard>

        <VisualCard title="status mix" subtitle="response class share" icon={Activity}>
          <StatusMix slices={statusMix} />
        </VisualCard>

        <VisualCard title="ttft profile" subtitle="time to first token" icon={Timer}>
          <LatencyRibbon profile={ttftProfile} color={LATENCY_COLORS.ttft} />
        </VisualCard>
      </div>

      {/* Ranked breakdowns, click-through into the existing group filter */}
      <SectionHeading label="Top contributors" hint="click a row to filter" />
      <div className="grid gap-4 xl:grid-cols-3">
        <VisualCard
          title={groupDim === "model" ? "top models" : "by model"}
          subtitle="requests · spend"
          icon={Server}
        >
          <ShareBars
            rows={modelRows}
            limit={6}
            showRank
            activeName={filterGroup?.dim === "model" ? filterGroup.name : null}
            onSelect={groupDim === "model" ? (name) => toggleGroupFilter(name) : undefined}
            emptyLabel="No requests in this window."
          />
        </VisualCard>

        <VisualCard
          title={groupDim === "key" ? "spend by key" : "by key"}
          subtitle="cost per virtual key"
          icon={KeyRound}
        >
          <ShareBars
            rows={keyRows}
            limit={6}
            barColor="rgba(168,85,247,0.55)"
            activeName={filterGroup?.dim === "key" ? filterGroup.name : null}
            onSelect={groupDim === "key" ? (name) => toggleGroupFilter(name) : undefined}
            emptyLabel="No spend in this window."
          />
        </VisualCard>

        <VisualCard
          title={groupDim === "provider" ? "provider load" : "by provider"}
          subtitle="requests · error share"
          icon={Server}
        >
          <ShareBars
            rows={providerRows}
            limit={6}
            barColor="rgba(52,211,153,0.5)"
            activeName={filterGroup?.dim === "provider" ? filterGroup.name : null}
            onSelect={groupDim === "provider" ? (name) => toggleGroupFilter(name) : undefined}
            emptyLabel="No requests in this window."
          />
        </VisualCard>
      </div>

      {/* Charts: TPS area chart + token share donut */}
      <SectionHeading label="Performance" hint="throughput, share and latency" />
      <div className="grid gap-4 xl:grid-cols-2">
        <Card>
          <CardHeader
            title="Output throughput over time"
            right={
              <span className="flex items-center gap-3 text-[11px] text-[var(--admin-text-dim)]">
                <span className="flex items-center gap-1.5">
                  <span className="h-0.5 w-3 rounded bg-[#3b82f6]" /> avg
                </span>
                <span className="flex items-center gap-1.5">
                  <span className="h-0.5 w-3 rounded bg-[#a855f7]" /> p95
                </span>
              </span>
            }
          />
          <div className="h-[260px] p-3">
            <ResponsiveContainer width="100%" height="100%">
              <AreaChart data={tpsBuckets} margin={{ top: 8, right: 8, left: 0, bottom: 0 }}>
                <defs>
                  <linearGradient id="grad-tps-avg" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stopColor="#3b82f6" stopOpacity={0.20} />
                    <stop offset="100%" stopColor="#3b82f6" stopOpacity={0.01} />
                  </linearGradient>
                  <linearGradient id="grad-tps-p95" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stopColor="#a855f7" stopOpacity={0.10} />
                    <stop offset="100%" stopColor="#a855f7" stopOpacity={0} />
                  </linearGradient>
                </defs>
                <CartesianGrid strokeDasharray="2 4" stroke="#ffffff" strokeOpacity={0.045} vertical={false} />
                <XAxis
                  dataKey="t"
                  tickFormatter={(t: number) =>
                    range === 0 || range > 1440 ? fmtDateTime(t) : fmtTime(t)
                  }
                  minTickGap={48}
                  tick={{ fontSize: 11, fill: "#848c99" }}
                  tickLine={false}
                />
                <YAxis width={36} tick={{ fontSize: 11, fill: "#848c99" }} tickLine={false} />
                <Tooltip
                  content={<ChartTooltip fmt={(v) => `${Number(v).toFixed(1)} tok/s`} />}
                  cursor={{ stroke: "#3b82f6", strokeOpacity: 0.3 }}
                />
                <Area
                  type="monotone"
                  dataKey="tps_p95"
                  name="p95"
                  stroke="#a855f7"
                  strokeWidth={2}
                  strokeDasharray="4 4"
                  fill="url(#grad-tps-p95)"
                  fillOpacity={1}
                  dot={false}
                  activeDot={{ r: 4, strokeWidth: 0 }}
                />
                <Area
                  type="monotone"
                  dataKey="tps_avg"
                  name="avg"
                  stroke="#3b82f6"
                  strokeWidth={2.5}
                  fill="url(#grad-tps-avg)"
                  fillOpacity={1}
                  dot={false}
                  activeDot={{ r: 4, strokeWidth: 0 }}
                />
              </AreaChart>
            </ResponsiveContainer>
          </div>
        </Card>

        <Card>
          <CardHeader title="Token share" />
          <div className="relative h-[260px] p-3">
            {share.length === 0 ? (
              <EmptyState>No tokens recorded in this window.</EmptyState>
            ) : (
              <>
                <ResponsiveContainer width="100%" height="100%">
                  <PieChart>
                    <Pie
                      data={share}
                      dataKey="value"
                      nameKey="name"
                      innerRadius={55}
                      outerRadius={85}
                      paddingAngle={2}
                      stroke="none"
                      onMouseEnter={(_, i) => setHoveredSlice(i)}
                      onMouseLeave={() => setHoveredSlice(null)}
                    >
                      {share.map((s, i) => (
                        <Cell
                          key={s.name}
                          fill={s.color}
                          style={{
                            opacity: hoveredSlice === null || hoveredSlice === i ? 1 : 0.35,
                            filter:
                              hoveredSlice === i
                                ? `drop-shadow(0 0 8px ${s.color}66)`
                                : undefined,
                            transition: "opacity 200ms, filter 200ms",
                            outline: "none",
                          }}
                        />
                      ))}
                    </Pie>
                    <Tooltip
                      content={<ChartTooltip fmt={(v) => fmtInt(Number(v))} />}
                    />
                  </PieChart>
                </ResponsiveContainer>
                {/* center label overlay — swaps to the hovered slice */}
                <div className="pointer-events-none absolute inset-0 flex flex-col items-center justify-center">
                  {hoveredSlice !== null && share[hoveredSlice] ? (
                    <>
                      <span className="admin-label">{share[hoveredSlice].name}</span>
                      <span className="font-mono text-[20px] font-medium tracking-[-0.03em] tabular-nums text-[var(--admin-text)]">
                        {fmtTokens(share[hoveredSlice].value)}
                      </span>
                      <span className="mt-0.5 font-mono text-[11px] text-[var(--admin-text-dim)]">
                        {totalTokens > 0 ? fmtPct(share[hoveredSlice].value / totalTokens) : "0%"}
                      </span>
                    </>
                  ) : (
                    <>
                      <span className="font-mono text-[20px] font-medium tracking-[-0.03em] tabular-nums text-[var(--admin-text)]">
                        {fmtTokens(totalTokens)}
                      </span>
                      <span className="admin-label mt-1">total tokens</span>
                    </>
                  )}
                </div>
                {/* custom legend — interactive, syncs with the donut */}
                <div className="absolute bottom-3 left-0 right-0 flex flex-wrap items-center justify-center gap-x-3 gap-y-1 px-4">
                  {share.map((s, i) => (
                    <button
                      key={s.name}
                      type="button"
                      onMouseEnter={() => setHoveredSlice(i)}
                      onMouseLeave={() => setHoveredSlice(null)}
                      onFocus={() => setHoveredSlice(i)}
                      onBlur={() => setHoveredSlice(null)}
                      className={`flex min-h-[24px] items-center gap-1.5 rounded-md px-1 text-[11px] text-[var(--admin-text-muted)] transition-colors ${
                        hoveredSlice === i ? "bg-white/[0.05]" : ""
                      } focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--admin-accent)]`}
                    >
                      <span className="h-0.5 w-3 rounded" style={{ backgroundColor: s.color }} />
                      {s.name}
                      <span className="font-mono tabular-nums text-[var(--admin-text-dim)]">
                        {fmtPct(s.value / totalTokens)}
                      </span>
                    </button>
                  ))}
                </div>
              </>
            )}
          </div>
        </Card>
      </div>

      {/* Latency distribution histogram */}
      <Card className="mt-4">
        <CardHeader
          title="Latency distribution"
          right={
            <span className="flex items-center gap-2 text-[11px] text-[var(--admin-text-dim)]">
              <span className="flex items-center gap-1.5">
                <span
                  className="h-0.5 w-3 rounded"
                  style={{ backgroundColor: LATENCY_COLORS.ttft }}
                />
                ttft
              </span>
              <span className="flex items-center gap-1.5">
                <span
                  className="h-0.5 w-3 rounded"
                  style={{ backgroundColor: LATENCY_COLORS.total }}
                />
                total
              </span>
              <Select
                value={latencyMetric}
                onChange={(v) => setLatencyMetric(v as LatencyMetric)}
                aria-label="Latency metric"
                options={[
                  { value: "ttft", label: "ttft" },
                  { value: "total", label: "total latency" },
                ]}
              />
            </span>
          }
        />
        <div className="h-[260px] p-3">
          {!hasLatency ? (
            <EmptyState>No latency data in this window.</EmptyState>
          ) : (
            <ResponsiveContainer width="100%" height="100%">
              <BarChart data={latBuckets} margin={{ top: 8, right: 8, left: 0, bottom: 0 }}>
                <defs>
                  <linearGradient id="grad-latency" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stopColor={latColor} stopOpacity={0.5} />
                    <stop offset="100%" stopColor={latColor} stopOpacity={0.08} />
                  </linearGradient>
                </defs>
                <CartesianGrid strokeDasharray="2 4" stroke="#ffffff" strokeOpacity={0.045} vertical={false} />
                <XAxis
                  dataKey="label"
                  tick={{ fontSize: 11, fill: "#848c99" }}
                  tickLine={false}
                />
                <YAxis
                  width={36}
                  allowDecimals={false}
                  tick={{ fontSize: 11, fill: "#848c99" }}
                  tickLine={false}
                />
                <Tooltip
                  content={<ChartTooltip fmt={(v) => `${fmtInt(Number(v))} requests`} />}
                  cursor={{ fill: `${latColor}0D` }}
                />
                <Bar
                  dataKey="count"
                  name={latencyMetric === "ttft" ? "ttft" : "latency"}
                  fill="url(#grad-latency)"
                  stroke={latColor}
                  strokeWidth={1}
                  radius={[4, 4, 0, 0]}
                  maxBarSize={80}
                />
              </BarChart>
            </ResponsiveContainer>
          )}
        </div>
      </Card>

      {/* Grouped summary with inline bar indicators */}
      <SectionHeading label="Requests" hint="grouped summary and per-request log" />
      <Card>
        <CardHeader
          title="Grouped summary"
          subtitle="Click a row to filter the charts above"
          right={
            <Select
              value={groupDim}
              onChange={onGroupDimChange}
              aria-label="Group summary by"
              options={[
                { value: "model", label: "by model" },
                { value: "key", label: "by key" },
                { value: "provider", label: "by provider" },
              ]}
            />
          }
        />
        {groupRows.length === 0 ? (
          <EmptyState>No requests in this window.</EmptyState>
        ) : (
          <div className="admin-table">
            <div
              role="region"
              aria-label="Grouped summary table, scrollable"
              tabIndex={0}
              className="admin-scroll overflow-x-auto focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-400/50"
            >
              <table className="w-full text-left">
                <thead>
                  <tr>
                    <th>{groupDim}</th>
                    <th>distribution</th>
                    <th>requests</th>
                    <th>tokens</th>
                    <th>cost</th>
                    <th>avg output tok/s</th>
                    <th>errors</th>
                  </tr>
                </thead>
                <tbody>
                  {pagedGroupRows.map((r) => {
                    const isActive =
                      filterGroup?.dim === groupDim && filterGroup.name === r.name;
                    return (
                      <tr
                        key={r.name}
                        onClick={() => toggleGroupFilter(r.name)}
                        className={`cursor-pointer ${
                          isActive ? "ring-1 ring-inset ring-violet-500/30" : ""
                        }`}
                      >
                        <td className="font-medium">{r.name}</td>
                        <td style={{ width: "30%", minWidth: "120px" }}>
                          <div className="flex items-center gap-2">
                            <div className="h-1.5 flex-1 overflow-hidden rounded-full bg-white/[0.05]">
                              <div
                                className={`h-full rounded-full ${
                                  isActive
                                    ? "bg-gradient-to-r from-violet-500/70 to-fuchsia-500/70"
                                    : "bg-gradient-to-r from-blue-500/60 to-violet-500/60"
                                }`}
                                style={{ width: `${(r.requests / maxGroupReqs) * 100}%` }}
                              />
                            </div>
                          </div>
                        </td>
                        <td className="font-mono tabular-nums">{fmtInt(r.requests)}</td>
                        <td className="font-mono tabular-nums">{fmtTokens(r.tokens)}</td>
                        <td className="font-mono tabular-nums">{fmtUsd(r.cost)}</td>
                        <td className="font-mono tabular-nums">{r.avgTps.toFixed(1)}</td>
                        <td className={`font-mono tabular-nums ${r.errs > 0 ? "text-red-400" : ""}`}>
                          {fmtInt(r.errs)}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            {groupPageCount > 1 && (
              <div className="admin-pager">
                <span className="admin-pager-info">
                  {fmtInt(safeGroupPage * GROUP_PAGE_SIZE + 1)}–
                  {fmtInt(Math.min(groupRows.length, (safeGroupPage + 1) * GROUP_PAGE_SIZE))} of{" "}
                  {fmtInt(groupRows.length)} {groupDim}s
                </span>
                <div className="admin-pager-controls">
                  <button
                    type="button"
                    className="admin-pager-btn"
                    onClick={() => {
                      setGroupPage(Math.max(0, safeGroupPage - 1));
                      scrollMainToTop();
                    }}
                    disabled={safeGroupPage === 0}
                    aria-label="Previous page"
                  >
                    <ChevronLeft size={14} />
                  </button>
                  {Array.from({ length: groupPageCount }, (_, i) => i)
                    .filter(
                      (i) =>
                        i === 0 || i === groupPageCount - 1 || Math.abs(i - safeGroupPage) <= 1,
                    )
                    .map((i, idx, arr) => (
                      <span key={i} className="contents">
                        {idx > 0 && i - arr[idx - 1] > 1 && (
                          <span className="admin-pager-gap" aria-hidden>
                            …
                          </span>
                        )}
                        <button
                          type="button"
                          className={`admin-pager-btn${i === safeGroupPage ? " is-active" : ""}`}
                          onClick={() => {
                            setGroupPage(i);
                            scrollMainToTop();
                          }}
                          aria-current={i === safeGroupPage ? "page" : undefined}
                        >
                          {i + 1}
                        </button>
                      </span>
                    ))}
                  <button
                    type="button"
                    className="admin-pager-btn"
                    onClick={() => {
                      setGroupPage(Math.min(groupPageCount - 1, safeGroupPage + 1));
                      scrollMainToTop();
                    }}
                    disabled={safeGroupPage >= groupPageCount - 1}
                    aria-label="Next page"
                  >
                    <ChevronRight size={14} />
                  </button>
                </div>
              </div>
            )}
          </div>
        )}
      </Card>

      {/* Requests table */}
      <Card className="admin-req-card mt-4">
        <CardHeader
          title="Requests"
          right={
            <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">
              {fmtInt(sorted.length)} rows · {filterGroup
                ? `filtered by ${filterGroup.dim}: ${filterGroup.name}`
                : "click a column to sort"}
              {reqPageCount > 1 && ` · page ${fmtInt(safeReqPage + 1)} of ${fmtInt(reqPageCount)}`}
            </span>
          }
        />
        {sorted.length === 0 ? (
          <EmptyState>No requests in this window.</EmptyState>
        ) : (
          <Table
            head={[
              <SortHeader key="time" label="time" k="time" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="key" label="key" k="key" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="model" label="model" k="model" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="provider" label="provider" k="provider" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="status" label="status" k="status" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="tok_in" label="tok in" k="tok_in" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="cached" label="cached" k="cached" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="reasoning" label="reasoning" k="reasoning" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="out" label="out" k="out" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="tps" label="output tok/s" k="tps" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="ttft" label="ttft" k="ttft" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="latency" label="latency" k="latency" active={sortKey} dir={sortDir} onSort={onSort} />,
              <SortHeader key="cost" label="cost" k="cost" active={sortKey} dir={sortDir} onSort={onSort} />,
            ]}
            headSort={{
              [USAGE_SORT_COLUMNS.indexOf(sortKey)]: sortDir === "asc" ? ("ascending" as const) : ("descending" as const),
            }}
          >
            {visibleRows.map((l) => (
              <tr
                key={l.request_id}
                data-status={l.status >= 500 ? "5xx" : l.status >= 400 ? "4xx" : "ok"}
              >
                <TD className="font-mono text-[12px] text-[var(--admin-text-dim)]">{fmtDateTime(l.ts)}</TD>
                <TD>{l.key_alias || "(none)"}</TD>
                <TD>{l.model_group}</TD>
                <TD className="text-[var(--admin-text-muted)]">{l.provider}</TD>
                <TD>
                  <Badge tone={statusTone(l.status)}>{l.status}</Badge>
                </TD>
                <TD className="font-mono tabular-nums">{fmtInt(l.tok_in)}</TD>
                <TD className="font-mono tabular-nums">{fmtInt(l.tok_cached)}</TD>
                <TD className="font-mono tabular-nums">{fmtInt(l.tok_reasoning)}</TD>
                <TD className="font-mono tabular-nums">{fmtInt(l.tok_out)}</TD>
                <TD className="font-mono tabular-nums">{l.tps > 0 ? l.tps.toFixed(1) : "—"}</TD>
                <TD className="font-mono tabular-nums">{l.ttft_ms > 0 ? `${Math.round(l.ttft_ms)} ms` : "—"}</TD>
                <TD className="font-mono tabular-nums">{fmtInt(l.latency_ms)} ms</TD>
                <TD className="font-mono tabular-nums">{fmtUsd(l.cost)}</TD>
              </tr>
            ))}
            <tr className="border-t border-[var(--admin-border)] bg-white/[0.02] font-medium">
              <TD colSpan={5}>Totals · {fmtInt(requests)} requests</TD>
              <TD className="font-mono tabular-nums">{fmtInt(tokIn)}</TD>
              <TD className="font-mono tabular-nums">{fmtInt(tokCached)}</TD>
              <TD className="font-mono tabular-nums">{fmtInt(tokReasoning)}</TD>
              <TD className="font-mono tabular-nums">{fmtInt(tokOut)}</TD>
              <TD className="font-mono tabular-nums">{avgTps.toFixed(1)}</TD>
              <TD className="font-mono tabular-nums text-[var(--admin-text-dim)]">—</TD>
              <TD className="font-mono tabular-nums text-[var(--admin-text-dim)]">—</TD>
              <TD className="font-mono tabular-nums">{fmtUsd(cost)}</TD>
            </tr>
          </Table>
        )}
        {reqPageCount > 1 && (
          <nav className="admin-pager" aria-label="Requests pages">
            <span className="admin-pager-info">
              {fmtInt(safeReqPage * REQ_PAGE_SIZE + 1)}–
              {fmtInt(Math.min(sorted.length, (safeReqPage + 1) * REQ_PAGE_SIZE))} of {fmtInt(sorted.length)}
            </span>
            <div className="admin-pager-controls">
              <button
                type="button"
                className="admin-pager-btn"
                onClick={() => setReqPage(Math.max(0, safeReqPage - 1))}
                disabled={safeReqPage === 0}
                aria-label="Previous page"
              >
                <ChevronLeft size={14} />
              </button>
              {Array.from({ length: reqPageCount }, (_, i) => i)
                .filter((i) => i === 0 || i === reqPageCount - 1 || Math.abs(i - safeReqPage) <= 1)
                .map((i, idx, arr) => (
                  <span key={i} className="contents">
                    {idx > 0 && i - arr[idx - 1] > 1 && (
                      <span className="admin-pager-gap" aria-hidden>…</span>
                    )}
                    <button
                      type="button"
                      className={`admin-pager-btn${i === safeReqPage ? " is-active" : ""}`}
                      onClick={() => setReqPage(i)}
                      aria-current={i === safeReqPage ? "page" : undefined}
                      aria-label={`Page ${i + 1}`}
                    >
                      {i + 1}
                    </button>
                  </span>
                ))}
              <button
                type="button"
                className="admin-pager-btn"
                onClick={() => setReqPage(Math.min(reqPageCount - 1, safeReqPage + 1))}
                disabled={safeReqPage >= reqPageCount - 1}
                aria-label="Next page"
              >
                <ChevronRight size={14} />
              </button>
            </div>
          </nav>
        )}
      </Card>
    </div>
  );
}

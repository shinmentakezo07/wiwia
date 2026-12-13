// Models — the routing ledger.
//
// A model group is the name a caller sends; its deployments are the accounts
// that name fans out to. So the page is ONE ruled ledger, not a wall of cards:
// each group is a header row (name, aliases, its traffic split, rolled-up
// health), and each deployment is a row indented beneath it. At the live pod
// scale (58 groups / 72 deployments) five cards per screen that you have to
// hunt through is not an adequate answer; a single column you scroll top to
// bottom and compare across is.
//
// What the ledger states, and why each column earns its place:
//
//   * route      provider, state, model id — the three facts that identify a
//                deployment. State is a WORD in the state colour, not a pill:
//                a pill per row is a wall of chips that reads as decoration.
//   * split      the deployment's real share of routable traffic, drawn to
//                scale (the same measure the router composes), plus the
//                weight, which is the one control the operator touches.
//   * p95 / live latency and in-flight — the two figures that legitimately
//                move a weight; right-aligned so a scan compares like values.
//   * neighbours at the group level: every other account's colour, so an
//                operator can see redundancy without expanding anything.
//
// Colour is spent in exactly one place: the provider hue, shared with the
// Combos editor and the Providers ledger through `providerHue`, so an account
// is recognisable before its name is read. Everything else is greyscale.
//
// The old layout (one card per group, a wrapped pile of chips) put the same
// facts on screen in a different shape on every breakpoint; below md it also
// dropped the p95 / in-flight figures entirely. This version keeps ONE
// composition: a grid whose tracks shrink, with a scrollable header rail when
// the viewport cannot hold every column — no data leaves the page at 375px.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ChevronDown,
  ChevronRight,
  Layers,
  Search,
  Server,
  X,
} from "lucide-react";
import { Link } from "react-router-dom";
import { getModels, patchModelGroup } from "@/api/client";
import {
  aliasDisplayName,
  aliasForceMapping,
  aliasTarget,
  type DeploymentInfo,
  type ModelAliasEntry,
  type ModelGroup,
} from "@/api/types";
import { useAuth } from "@/api/auth";
import {
  EmptyState,
  ErrorText,
  Figure,
  IconButton,
  Input,
  NumberInput,
  PageHeader,
  Select,
  Spinner,
} from "@/components/ui";
import { fmtInt } from "@/lib/format";
import {
  comboReadiness,
  deploymentShare,
  deploymentState,
  deploymentWeight,
  DEPLOYMENT_STATE_COLOR,
  DEPLOYMENT_STATE_TITLE,
  DEPLOYMENT_STATE_WORD,
  duplicateDeploymentIdents,
  routableDeployments,
  type DeploymentState,
} from "@/lib/deployment-health";
import { providerHue } from "@/lib/provider-hue";

const STRATEGIES = [
  { value: "simple-shuffle", label: "Weighted random (simple-shuffle)" },
  { value: "least-busy", label: "Least busy" },
  { value: "latency-based", label: "Latency based" },
];

const STATUS_FILTERS = [
  { value: "all", label: "All groups" },
  { value: "healthy", label: "Healthy" },
  { value: "attention", label: "Needs attention" },
  { value: "multi", label: "Several routes" },
] as const;

type StatusFilter = (typeof STATUS_FILTERS)[number]["value"];

const SORTS = [
  { value: "name", label: "Name" },
  { value: "deployments", label: "Route count" },
  { value: "weight", label: "Total weight" },
  { value: "attention", label: "Needs attention first" },
];

const FOCUS_RING =
  "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50";

// The ledger's tracks live in CSS (`.wl-row` / `.wl-tracks`, in styles.css),
// not here: the column guide, the group header and every deployment row read
// one declaration, so a heading can never drift from the values under it. The
// tracks are written once per breakpoint and every metric is rendered at every
// width — the narrow tracks shrink and the rail scrolls, rather than dropping
// the p95 / live figures the operator came for.

const HEAD =
  "text-[9.5px] font-semibold uppercase tracking-[0.13em] text-[var(--admin-text-dim)] whitespace-nowrap";

// -- group health -------------------------------------------------------------

interface GroupHealth {
  color: string;
  word: string;
  title: string;
  down: number;
  cooling: number;
  standby: number;
}

/** Roll the deployment states up into one status for the group header. */
function groupHealth(group: ModelGroup): GroupHealth {
  const readiness = comboReadiness(group.deployments);

  // A group with no deployments routes nothing. It is not "healthy" — it is
  // empty, and saying otherwise would report an idle group as a working one.
  if (readiness.total === 0) {
    return {
      color: DEPLOYMENT_STATE_COLOR.down,
      word: "no routes",
      title: "This group has no deployments — it cannot route any traffic.",
      down: 0,
      cooling: 0,
      standby: 0,
    };
  }

  const color =
    readiness.down > 0
      ? DEPLOYMENT_STATE_COLOR.down
      : readiness.cooling > 0
        ? DEPLOYMENT_STATE_COLOR.cooling
        : readiness.probation > 0
          ? DEPLOYMENT_STATE_COLOR.probation
          : DEPLOYMENT_STATE_COLOR.routing;

  const problems: string[] = [];
  if (readiness.down > 0) problems.push(`${fmtInt(readiness.down)} down`);
  if (readiness.cooling > 0) problems.push(`${fmtInt(readiness.cooling)} cooling`);
  if (readiness.probation > 0) problems.push(`${fmtInt(readiness.probation)} on probation`);

  return {
    color,
    word: problems.length > 0 ? problems.join(", ") : "all routing",
    title:
      problems.length > 0
        ? `${problems.join(", ")} — routing excludes the affected deployments.`
        : "Every deployment is available and in rotation.",
    down: readiness.down,
    cooling: readiness.cooling,
    standby: readiness.probation,
  };
}

/** A group is healthy only when it can actually serve. */
function isHealthy(g: ModelGroup): boolean {
  return g.deployments.length > 0 && g.deployments.every((d) => d.available);
}

// -- the weight editor --------------------------------------------------------

/**
 * Per-deployment weight editor.
 *
 * Commits on a short debounce rather than on an explicit Save button, so the
 * steppers, the keyboard and touch all behave the same. Blur and Escape
 * simply stop editing — committing on blur would fight the NumberInput
 * steppers, which move focus on mousedown and would commit the pre-click
 * value.
 */
function WeightEditor(props: {
  weight: number;
  disabled: boolean;
  disabledReason: string;
  pending: boolean;
  onSave: (w: number) => void;
}) {
  const [value, setValue] = useState(String(props.weight));
  const dirty = value !== String(props.weight);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  // The last weight this field committed. Enter and the debounce both commit,
  // and without this a single keystroke PATCHed twice (two audit rows, two
  // config writes) — AUDIT #378.
  const savedRef = useRef<number | null>(null);

  // Track the server value while idle so a refetch corrects the field, but
  // never yank the box out from under someone mid-edit.
  useEffect(() => {
    if (!dirty) {
      setValue(String(props.weight));
      savedRef.current = props.weight;
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [props.weight]);

  const saveRef = useRef(props.onSave);
  useEffect(() => {
    saveRef.current = props.onSave;
  });

  const save = useCallback((n: number) => {
    if (savedRef.current === n) return;
    savedRef.current = n;
    saveRef.current(n);
    // Show exactly what was committed. ``parseInt`` truncates a typed decimal,
    // and leaving "2.5" in the box kept ``dirty`` true forever, so every later
    // refetch was ignored and the field never agreed with the server
    // (AUDIT #378).
    setValue(String(n));
  }, []);

  useEffect(() => {
    if (!dirty || props.disabled) return;
    const n = parseInt(value, 10);
    if (!Number.isFinite(n) || n < 1) return;
    const t = setTimeout(() => {
      timerRef.current = null;
      save(n);
    }, 500);
    timerRef.current = t;
    return () => {
      clearTimeout(t);
      if (timerRef.current === t) timerRef.current = null;
    };
  }, [value, dirty, props.disabled, save]);

  const commit = useCallback(() => {
    // Enter commits now, so disarm the debounce first: leaving it armed PATCHed
    // the same weight a second time 500 ms later (AUDIT #378).
    if (timerRef.current !== null) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    const n = parseInt(value, 10);
    if (!Number.isFinite(n) || n < 1) {
      setValue(String(props.weight));
      return;
    }
    if (n !== props.weight) save(n);
    else setValue(String(n));
  }, [value, props.weight, save]);

  if (props.disabled) {
    return (
      <span
        className="wl-num inline-block"
        title={props.disabledReason}
        style={{ color: "var(--admin-text-dim)" }}
      >
        {props.weight}
      </span>
    );
  }

  return (
    <span className="wl-weight-editor inline-flex items-center justify-end">
      <NumberInput
        value={value}
        onChange={setValue}
        min={1}
        step={1}
        className="wl-weight px-1.5 text-center"
        aria-label={`Deployment weight, currently ${props.weight}`}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            commit();
          } else if (e.key === "Escape") {
            e.preventDefault();
            setValue(String(props.weight));
            e.currentTarget.blur();
          }
        }}
      />
      {props.pending && <Spinner className="h-3.5 w-3.5" />}
    </span>
  );
}

// -- split bar ----------------------------------------------------------------

const SPLIT_TIP = (d: DeploymentInfo, pct: number, state: DeploymentState) =>
  `${d.provider} · ${d.model_id}\n${Math.round(pct * 100)}% of routable traffic · weight ${deploymentWeight(d)}${
    state === "routing" ? "" : ` · ${DEPLOYMENT_STATE_WORD[state]}`
  }`;

/**
 * One continuous split, in deployment order, drawn to scale. Segments are
 * sized by the share the router actually composes; a deployment that is not
 * routing gets a hollow segment sized by the weight it WOULD carry, so a
 * cooling route still shows its slot instead of vanishing.
 */
function SplitBar(props: { group: ModelGroup; className?: string }) {
  const { group } = props;
  const routable = routableDeployments(group.deployments);
  const total = group.deployments.reduce((s, d) => s + deploymentWeight(d), 0) || 1;
  if (group.deployments.length === 0) return null;
  return (
    <span
      className={`wl-split ${props.className ?? ""}`}
      role="img"
      aria-label={`Traffic split — ${
        routable
          .map(
            (d) => `${d.provider} ${Math.round(deploymentShare(d, group.deployments) * 100)}%`,
          )
          .join(", ") || "nothing routing"
      }`}
    >
      {group.deployments.map((d, i) => {
        const state = deploymentState(d, routable);
        const pct = deploymentShare(d, group.deployments);
        return (
          <span
            key={`${d.provider}/${d.model_id}#${i}`}
            title={SPLIT_TIP(d, pct, state)}
            className={state === "routing" ? undefined : "wl-split-out"}
            style={{
              flexGrow: state === "routing" ? pct * 100 : deploymentWeight(d) / total,
              backgroundColor: state === "routing" ? providerHue(d.provider) : undefined,
            }}
          />
        );
      })}
    </span>
  );
}

// -- rows ---------------------------------------------------------------------

function AliasChip(props: { alias: string; v: string | ModelAliasEntry; target: string }) {
  const display = aliasDisplayName(props.v);
  const forced = aliasForceMapping(props.v);
  const title = [
    `Callers requesting "${props.alias}" are answered by ${props.target}.`,
    display ? `Display name: ${display}.` : null,
    forced ? null : "Soft mapping — falls through when this group is unavailable.",
  ]
    .filter(Boolean)
    .join(" ");
  return (
    <code
      title={title}
      className={`inline-flex max-w-full items-center gap-1 rounded border px-1.5 py-px font-mono text-[10.5px] leading-5 ${
        forced
          ? "border-white/[0.07] bg-white/[0.03] text-[var(--admin-text-muted)]"
          : "border-dashed border-white/[0.12] bg-transparent text-[var(--admin-text-dim)]"
      }`}
    >
      <span className="truncate">{props.alias}</span>
      {display && (
        <span className="hidden shrink-0 text-[var(--admin-text-dim)] lg:inline">
          · {display}
        </span>
      )}
    </code>
  );
}

function RouteRow(props: {
  d: DeploymentInfo;
  group: ModelGroup;
  routable: DeploymentInfo[];
  ambiguous: boolean;
  editable: boolean;
  pending: boolean;
  onSave: (group: string, ident: string, weight: number) => void;
}) {
  const { d, group, routable } = props;
  const ident = `${d.provider}/${d.model_id}`;
  const state = deploymentState(d, routable);
  const pct = deploymentShare(d, group.deployments);
  const hue = providerHue(d.provider);
  const live = state === "routing";
  const p95 = live && d.p95_latency_ms > 0 ? `${fmtInt(Math.round(d.p95_latency_ms))}ms` : "—";

  return (
    <li
      className="wl-row wl-dep relative items-center py-2 transition-colors hover:bg-white/[0.018]"
      data-state={state}
      style={{ ["--hue" as string]: hue }}
    >
      {/* route: provider, state, model id */}
      <div className="wl-indent min-w-0">
        <div className="flex min-w-0 items-center gap-2">
          <span className="wl-hue" aria-hidden />
          <span className="truncate text-[12.5px] font-medium text-[var(--admin-text)]">
            {d.provider}
          </span>
          <span
            className="wl-state shrink-0"
            style={{ color: DEPLOYMENT_STATE_COLOR[state] }}
            title={DEPLOYMENT_STATE_TITLE[state]}
          >
            {DEPLOYMENT_STATE_WORD[state]}
            {state === "cooling" && ` ${Math.ceil(d.cooldown_remaining_s)}s`}
          </span>
        </div>
        <p
          className="m-0 truncate pl-[18px] font-mono text-[10.5px] leading-5 text-[var(--admin-text-dim)]"
          title={d.model_id}
        >
          {d.model_id}
        </p>
      </div>

      {/* split: this deployment's share, measured, then the weight you touch.
          The percentage and the meter ride one row: the meter is the figure
          drawn to scale, not a second statement of it. */}
      <div className="wl-splitc min-w-0">
        <span
          className="absolute bottom-1.5 left-0 right-0 block h-[3px] rounded-full bg-white/[0.05]"
          aria-hidden
        >
          <span
            className="block h-full rounded-full transition-[width] duration-500"
            style={{
              width: `${pct * 100}%`,
              backgroundColor: live ? hue : "var(--admin-border-hover)",
            }}
          />
        </span>
        <div className="relative flex items-center justify-between gap-2">
          <span
            className="wl-num"
            style={{ color: live ? "var(--admin-text)" : "var(--admin-text-dim)" }}
            title={`${Math.round(pct * 100)}% of this group's routable traffic`}
          >
            {Math.round(pct * 100)}
            <span className="text-[var(--admin-text-dim)]">%</span>
          </span>
          <WeightEditor
            weight={d.weight}
            pending={props.pending}
            disabled={!props.editable || props.ambiguous}
            disabledReason={
              props.ambiguous
                ? "This group has two deployments with the same provider and model — the admin API keys weights by that pair, so it can only address one of them."
                : "Deployment weights are admin-only."
            }
            onSave={(w) => props.onSave(group.name, ident, w)}
          />
        </div>
      </div>

      {/* figures: one quiet line under the route on a phone, the ledger's own
          right-aligned tracks above it. Same markup, same values. */}
      <p className="wl-m wl-metric m-0 flex flex-wrap items-center gap-x-3 gap-y-0.5 font-mono text-[11px] tabular-nums text-[var(--admin-text-dim)]">
        <span title="p95 latency over the recent window">p95 {p95}</span>
        <span title="requests currently held by this deployment">
          live {live ? fmtInt(d.inflight) : "—"}
        </span>
        <span title="weight this deployment carries in the router's split">
          wt {deploymentWeight(d)}
        </span>
      </p>
      <span
        className="wl-num wl-c-p95 block text-right"
        title="p95 latency over the recent window"
      >
        {p95}
      </span>
      <span
        className="wl-num wl-c-live block text-right"
        title="requests currently held by this deployment"
      >
        {live ? fmtInt(d.inflight) : "—"}
      </span>
      <span
        className="wl-num wl-c-wt block text-right text-[var(--admin-text-muted)]"
        title="weight this deployment carries in the router's split"
      >
        {deploymentWeight(d)}
      </span>
      <span className="wl-c-nei block">
        <NeighbourRail d={d} group={group} routable={routable} />
      </span>
    </li>
  );
}

/** Every other account in the group, as a row of hues. On a wide screen this
 *  answers "what else serves this name" without reading the rows above. */
function NeighbourRail(props: { d: DeploymentInfo; group: ModelGroup; routable: DeploymentInfo[] }) {
  const others = props.group.deployments.filter((x) => x !== props.d);
  if (others.length === 0) {
    return (
      <span className="wl-meta block text-right" title="No other deployment serves this group">
        single route
      </span>
    );
  }
  return (
    <span
      className="flex items-center justify-end gap-1.5"
      role="img"
      aria-label={`Other deployments in this group: ${others.map((d) => d.provider).join(", ")}`}
    >
      <span className="flex items-center gap-0.5" aria-hidden>
        {others.map((d, i) => (
          <span
            key={`${d.provider}/${d.model_id}#${i}`}
            title={`${d.provider} · ${DEPLOYMENT_STATE_WORD[deploymentState(d, props.routable)]}`}
            className="wl-hue"
            style={{
              backgroundColor: providerHue(d.provider),
              opacity: deploymentState(d, props.routable) === "routing" ? 1 : 0.3,
            }}
          />
        ))}
      </span>
      <span className="wl-num !text-[10.5px] text-[var(--admin-text-dim)]">
        +{others.length}
      </span>
    </span>
  );
}

function GroupHeader(props: {
  g: ModelGroup;
  aliases: Record<string, string | ModelAliasEntry>;
  open: boolean;
  onToggle: () => void;
  panelId: string;
  titleId: string;
}) {
  const { g } = props;
  const health = groupHealth(g);
  const routable = routableDeployments(g.deployments);
  const inflight = g.deployments.reduce((n, d) => n + (d.available ? d.inflight : 0), 0);
  const p95s = routable.map((d) => d.p95_latency_ms).filter((v) => v > 0);
  const bestP95 = p95s.length ? Math.min(...p95s) : 0;
  const totalWeight = g.deployments.reduce((s, d) => s + deploymentWeight(d), 0);
  const dupIdents = duplicateDeploymentIdents(g.deployments);
  const aliasEntries = Object.entries(props.aliases).filter(
    ([, v]) => aliasTarget(v) === g.name,
  );

  return (
    <button
      type="button"
      onClick={props.onToggle}
      aria-expanded={props.open}
      aria-controls={props.panelId}
      className={`wl-row wl-group-head w-full items-center border-t border-[var(--admin-border)] bg-white/[0.022] py-2.5 text-left transition-colors first:border-t-0 hover:bg-white/[0.035] ${FOCUS_RING}`}
    >
      <div className="min-w-0">
        <div className="flex min-w-0 items-center gap-2">
          <ChevronRight
            size={13}
            aria-hidden
            className={`shrink-0 text-[var(--admin-text-dim)] transition-transform duration-150 ${
              props.open ? "rotate-90" : ""
            }`}
          />
          <h3
            id={props.titleId}
            className="m-0 min-w-0 truncate text-[13.5px] font-semibold tracking-[-0.01em] text-[var(--admin-text)]"
          >
            {g.name}
          </h3>
          <span className="wl-state wl-group-health shrink-0" style={{ color: health.color }}>
            {health.word}
          </span>
          {dupIdents.length > 0 && (
            <span
              className="shrink-0 rounded border border-amber-400/25 px-1 font-mono text-[10px] leading-4 text-amber-300/90"
              title={`${dupIdents.join(", ")} appear twice in this group. The admin API keys weights by provider + model, so it can only address one of each pair.`}
            >
              dup
            </span>
          )}
        </div>
        <p className="wl-meta m-0 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 pl-[21px]">
          <span className="shrink-0 font-mono tabular-nums">
            {fmtInt(g.deployments.length)} route{g.deployments.length === 1 ? "" : "s"}
          </span>
          {aliasEntries.length > 0 ? (
            <>
              <span aria-hidden className="text-[var(--admin-border)]">
                ·
              </span>
              <span className="shrink-0">requested as</span>
              {aliasEntries.map(([alias, v]) => (
                <AliasChip key={alias} alias={alias} v={v} target={g.name} />
              ))}
            </>
          ) : (
            <span className="shrink-0 text-[var(--admin-text-dim)]">no aliases</span>
          )}
        </p>
      </div>

      {/* the group's whole split, at real scale */}
      <div className="min-w-0">
        <SplitBar group={g} className="w-full" />
        <div className="mt-1.5 flex items-center gap-1.5">
          <span className="wl-meta truncate tabular-nums">
            {routable.length}/{g.deployments.length} routing
          </span>
          <span
            className="wl-c-nei ml-auto flex shrink-0 items-center gap-0.5"
            title="Every account in this group; a hollow dot is not routing"
          >
            {g.deployments.slice(0, 6).map((d, i) => (
              <span
                key={`${d.provider}/${d.model_id}#${i}`}
                className="wl-hue !h-1.5 !w-1.5 !rounded-full"
                style={{
                  backgroundColor: providerHue(d.provider),
                  opacity: deploymentState(d, routable) === "routing" ? 1 : 0.3,
                }}
              />
            ))}
          </span>
        </div>
      </div>

      {/* The rolled-up figures, on the same tracks as the rows below them. */}
      <p className="wl-m wl-metric m-0 flex flex-wrap items-center gap-x-3 gap-y-0.5 font-mono text-[11px] tabular-nums text-[var(--admin-text-dim)]">
        <span title="best p95 among routable deployments">
          p95 {bestP95 ? `${fmtInt(Math.round(bestP95))}ms` : "—"}
        </span>
        <span title="requests in flight across this group">{fmtInt(inflight)} live</span>
        <span title="sum of deployment weights">Σ wt {fmtInt(totalWeight)}</span>
      </p>
      <span
        className="wl-num wl-c-p95 block text-right"
        title="best p95 among routable deployments"
      >
        {bestP95 ? `${fmtInt(Math.round(bestP95))}ms` : "—"}
      </span>
      <span
        className="wl-num wl-c-live block text-right"
        title="requests in flight across this group"
      >
        {fmtInt(inflight)}
      </span>
      <span
        className="wl-num wl-c-wt block text-right text-[var(--admin-text-muted)]"
        title="sum of deployment weights"
      >
        {fmtInt(totalWeight)}
      </span>
      <span className="wl-c-nei block text-right">
        <span className="wl-meta">
          {g.deployments.length === 1 ? "single route" : `${fmtInt(g.deployments.length)} accounts`}
        </span>
      </span>
    </button>
  );
}

// -- loading skeleton ---------------------------------------------------------

function ModelsSkeleton() {
  return (
    <div aria-hidden aria-busy="true">
      <div className="mb-5 space-y-2">
        <span className="admin-skeleton block h-7 w-28" />
        <span className="admin-skeleton block h-3 w-80 max-w-full" />
      </div>
      {/* The summary line, in the same shape as the loaded page, so the
          layout does not jump when the data arrives. */}
      <div className="mb-5 flex items-center gap-x-7 gap-y-4 border-y border-[var(--admin-border)] py-4">
        {[0, 1, 2, 3, 4].map((i) => (
          <span key={i} className="flex flex-col gap-2">
            <span className="admin-skeleton block h-5 w-16" />
            <span className="admin-skeleton block h-2 w-20" />
          </span>
        ))}
      </div>
      <div className="wl-shell">
        {[0, 1, 2].map((g) => (
          <div key={g} className="border-t border-[var(--admin-border)] px-3 py-2.5 first:border-t-0">
            <span className="admin-skeleton mb-2 block h-4 w-52" />
            <div className="space-y-2 pl-[21px]">
              <span className="admin-skeleton block h-2 w-full max-w-[22rem]" />
              <span className="admin-skeleton block h-2 w-40" />
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

// -- page ---------------------------------------------------------------------

export function ModelsPage() {
  const qc = useQueryClient();
  const { user } = useAuth();
  const editable = user?.role === "admin";
  const [error, setError] = useState<string | null>(null);
  const [q, setQ] = useState("");
  const [status, setStatus] = useState<StatusFilter>("all");
  const [provider, setProvider] = useState("");
  const [sort, setSort] = useState("name");
  const [pendingIdent, setPendingIdent] = useState<string | null>(null);
  // Which groups are open. Held here (not per row) so "expand all" is one
  // state change rather than a loop of drill-downs.
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set());
  const query = useQuery({ queryKey: ["models"], queryFn: getModels, refetchInterval: 30_000 });

  // Hooks must run unconditionally: declared before the loading/error early
  // returns, reading query.data at call time inside the mutation.
  const setStrategy = useMutation({
    mutationFn: (strategy: string) => {
      const groups = query.data?.groups ?? [];
      if (!groups.length) return Promise.reject(new Error("no groups to patch"));
      // strategy is global router state; any known group path applies it
      return patchModelGroup(groups[0].name, { strategy });
    },
    onSuccess: () => void qc.invalidateQueries({ queryKey: ["models"] }),
    onError: (e) => setError(e.message),
  });

  const patchWeight = useMutation({
    mutationFn: (v: { group: string; ident: string; weight: number }) =>
      patchModelGroup(v.group, { weights: { [v.ident]: v.weight } }),
    onSuccess: () => void qc.invalidateQueries({ queryKey: ["models"] }),
    onError: (e) => setError(e.message),
    onSettled: () => setPendingIdent(null),
  });

  const save = useCallback(
    (group: string, ident: string, weight: number) => {
      setError(null);
      setPendingIdent(ident);
      patchWeight.mutate({ group, ident, weight });
    },
    [patchWeight],
  );

  const providers = useMemo(() => {
    const groups = query.data?.groups ?? [];
    return [...new Set(groups.flatMap((g) => g.deployments.map((d) => d.provider)))].sort();
  }, [query.data]);

  const visible = useMemo(() => {
    const groups = query.data?.groups ?? [];
    const aliases = query.data?.aliases ?? {};
    const terms = q.toLowerCase().split(/\s+/).filter(Boolean);

    const filtered = groups.filter((g) => {
      // Alias names are searchable so a group is findable by the name a
      // client actually requests.
      const aliasKeys = Object.entries(aliases)
        .filter(([, v]) => aliasTarget(v) === g.name)
        .map(([k, v]) => `${k} ${aliasDisplayName(v) ?? ""}`);
      const hay = [
        g.name,
        ...aliasKeys,
        ...g.deployments.flatMap((d) => [d.provider, d.model_id]),
      ]
        .join(" ")
        .toLowerCase();
      if (terms.length > 0 && !terms.every((t) => hay.includes(t))) return false;

      if (provider && !g.deployments.some((d) => d.provider === provider)) return false;

      // A group with no deployments routes nothing, so it is not healthy —
      // same rule the filter counts use, so the count and the result agree.
      if (status === "healthy" && !isHealthy(g)) return false;
      if (status === "attention" && isHealthy(g)) return false;
      if (status === "multi" && g.deployments.length < 2) return false;

      return true;
    });

    const sorted = [...filtered];
    if (sort === "deployments") {
      sorted.sort(
        (a, b) => b.deployments.length - a.deployments.length || a.name.localeCompare(b.name),
      );
    } else if (sort === "weight") {
      const w = (g: ModelGroup) => g.deployments.reduce((s, d) => s + deploymentWeight(d), 0);
      sorted.sort((a, b) => w(b) - w(a) || a.name.localeCompare(b.name));
    } else if (sort === "attention") {
      const rank = (g: ModelGroup) => {
        const r = comboReadiness(g.deployments);
        return r.down * 4 + r.cooling * 2 + r.probation;
      };
      sorted.sort((a, b) => rank(b) - rank(a) || a.name.localeCompare(b.name));
    } else {
      sorted.sort((a, b) => a.name.localeCompare(b.name));
    }
    return sorted;
  }, [query.data, q, status, provider, sort]);

  // Counts for the filter rail, over ALL groups (not the search hits): the
  // counts answer "how many healthy groups exist", which is also the useful
  // number before any search text narrows the list.
  const filterCounts = useMemo<Record<StatusFilter, number>>(() => {
    const groups = query.data?.groups ?? [];
    const healthy = groups.filter(isHealthy).length;
    return {
      all: groups.length,
      healthy,
      attention: groups.length - healthy,
      multi: groups.filter((g) => g.deployments.length >= 2).length,
    };
  }, [query.data]);

  if (query.isLoading) return <ModelsSkeleton />;
  if (query.error) return <ErrorText>{query.error.message}</ErrorText>;

  const data = query.data!;
  const allDeployments = data.groups.flatMap((g) => g.deployments);
  const healthy = allDeployments.filter((d) => d.available).length;
  const attention = allDeployments.length - healthy;
  // Available but held back by the router while a healthy sibling serves.
  const standby = data.groups.reduce((n, g) => n + comboReadiness(g.deployments).probation, 0);
  const groupsDown = data.groups.filter((g) => g.deployments.length === 0).length;
  const totalGroups = data.groups.length;
  const totalDeployments = allDeployments.length;
  const hasFilters = q !== "" || status !== "all" || provider !== "";
  const allOpen = visible.length > 0 && visible.every((g) => !collapsed.has(g.name));

  const byProviderCount = new Map<string, number>();
  for (const d of allDeployments) {
    byProviderCount.set(d.provider, (byProviderCount.get(d.provider) ?? 0) + 1);
  }
  const providerShares = [...byProviderCount.entries()].sort(
    (a, b) => b[1] - a[1] || a[0].localeCompare(b[0]),
  );

  // Strategy label for the read-only (non-admin) view.
  const strategyLabel = STRATEGIES.find((s) => s.value === data.strategy)?.label ?? data.strategy;

  const resetFilters = () => {
    setQ("");
    setStatus("all");
    setProvider("");
  };

  return (
    <div className="wl-page">
      <PageHeader
        title="Models"
        subtitle={
          editable
            ? "Every model group, the deployments behind it, and how the router splits traffic across them."
            : "Every model group and its deployments. Read-only — ask an admin to change weights."
        }
        right={
          editable ? (
            <label className="flex items-center gap-2">
              <span className="sr-only">Routing strategy</span>
              <Select
                value={data.strategy}
                onChange={(s) => {
                  if (!data.groups.length) return;
                  // PATCH applies globally on the router settings; any group path works.
                  setStrategy.mutate(s);
                }}
                className="min-h-11 max-w-[15rem]"
                options={STRATEGIES}
              />
              {setStrategy.isPending && <Spinner className="h-4 w-4" />}
            </label>
          ) : (
            <span className="text-[12.5px] text-[var(--admin-text-dim)]">{strategyLabel}</span>
          )
        }
      />

      {error && (
        <div className="mb-3">
          <ErrorText>{error}</ErrorText>
        </div>
      )}

      {/* Summary: one ruled line of figures, the same composition the
          Providers and Combos ledgers use — not a band of stat boxes. The
          square brackets are the router's view: [what it picks from / what
          exists]. */}
      <div className="mb-4 flex flex-wrap items-center gap-x-7 gap-y-4 border-y border-[var(--admin-border)] py-4">
        <Figure
          label="Routable"
          value={`${fmtInt(healthy)} of ${fmtInt(totalDeployments)}`}
          tone={
            totalDeployments === 0
              ? undefined
              : healthy === totalDeployments
                ? "var(--admin-success)"
                : healthy > 0
                  ? "var(--admin-warning)"
                  : "var(--admin-danger)"
          }
        />
        <Figure label="Model groups" value={fmtInt(totalGroups)} />
        <Figure label="Deployments" value={fmtInt(totalDeployments)} />
        <Figure
          label="Needs attention"
          value={fmtInt(attention)}
          tone={attention > 0 ? "var(--admin-warning)" : undefined}
        />
        <Figure
          label="Held back"
          value={fmtInt(standby)}
          tone={standby > 0 ? "var(--admin-accent)" : undefined}
        />
        {groupsDown > 0 && (
          <Figure
            label="Empty groups"
            value={fmtInt(groupsDown)}
            tone="var(--admin-danger)"
          />
        )}
        {providerShares.length > 0 ? (
          <span className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1.5 lg:ml-auto">
            {providerShares.map(([p, n]) => (
              <span
                key={p}
                className="flex items-center gap-1.5"
                title={`${n} deployment${n === 1 ? "" : "s"} on ${p}`}
              >
                <span className="wl-hue" style={{ backgroundColor: providerHue(p) }} aria-hidden />
                <span className="font-mono text-[11.5px] text-[var(--admin-text-muted)]">{p}</span>
                <span className="wl-num !text-[11px] text-[var(--admin-text-dim)]">{n}</span>
              </span>
            ))}
          </span>
        ) : null}
      </div>

      {/* Toolbar: search answers "find the name a client sent", the selects
          narrow and order. The clear control only exists once it would do
          something. */}
      <div className="mb-2 flex flex-wrap items-center gap-2">
        <div className="relative min-w-0 flex-1 basis-64">
          <Search
            size={14}
            aria-hidden
            className="pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-[var(--admin-text-dim)]"
          />
          <Input
            type="search"
            value={q}
            onChange={(e) => setQ(e.target.value)}
            placeholder="Search groups, aliases, providers, model ids…"
            aria-label="Search model groups"
            spellCheck={false}
            autoComplete="off"
            className="min-h-11 pl-9 pr-12"
          />
          {q !== "" && (
            <IconButton
              label="Clear search"
              onClick={() => setQ("")}
              className="absolute right-1 top-1/2 -translate-y-1/2"
            >
              <X size={14} />
            </IconButton>
          )}
        </div>
        <label className="flex items-center gap-1.5">
          <Server size={13} aria-hidden className="shrink-0 text-[var(--admin-text-dim)]" />
          <span className="sr-only">Filter by provider</span>
          <Select
            value={provider}
            onChange={setProvider}
            className="min-h-11"
            options={[
              { value: "", label: "All providers" },
              ...providers.map((p) => ({ value: p, label: p })),
            ]}
          />
        </label>
        <label className="flex items-center gap-1.5">
          <span className="sr-only">Sort groups</span>
          <Select value={sort} onChange={setSort} className="min-h-11" options={SORTS} />
        </label>
        {hasFilters && (
          <button
            type="button"
            onClick={resetFilters}
            className={`flex min-h-11 items-center gap-1.5 rounded-lg px-2 text-[12.5px] text-[var(--admin-text-dim)] transition-colors hover:text-[var(--admin-text)] ${FOCUS_RING}`}
          >
            <X size={13} aria-hidden /> Clear
          </button>
        )}
      </div>

      {/* Filter rail: quiet text choices with an underline on the active one,
          and the one control that changes the ledger's density. It wraps
          rather than scrolling on a phone, so no filter and no count is ever
          off-screen. */}
      <div className="mb-3 flex flex-wrap items-center gap-x-5 gap-y-0 border-b border-[var(--admin-border)]">
        {STATUS_FILTERS.map((o) => (
          <button
            key={o.value}
            type="button"
            aria-pressed={status === o.value}
            onClick={() => setStatus(o.value)}
            className={`wl-filter ${FOCUS_RING}`}
          >
            {o.label}
            <span className="ml-1.5 font-mono text-[11px] tabular-nums opacity-60">
              {fmtInt(filterCounts[o.value] ?? 0)}
            </span>
          </button>
        ))}
        <span className="ml-auto flex shrink-0 items-center gap-3">
          <span
            className="hidden py-2 font-mono text-[11px] tabular-nums text-[var(--admin-text-muted)] sm:inline"
            aria-live="polite"
          >
            {fmtInt(visible.length)} of {fmtInt(totalGroups)} groups
          </span>
          {visible.length > 0 && (
            <button
              type="button"
              onClick={() => {
                if (allOpen) setCollapsed(new Set(visible.map((g) => g.name)));
                else setCollapsed(new Set());
              }}
              aria-label={allOpen ? "Collapse every group" : "Expand every group"}
              className={`flex min-h-11 items-center gap-1 text-[11.5px] text-[var(--admin-text-dim)] transition-colors hover:text-[var(--admin-text)] ${FOCUS_RING}`}
            >
              <ChevronDown
                size={13}
                aria-hidden
                className={`transition-transform ${allOpen ? "rotate-180" : ""}`}
              />
              {allOpen ? "Collapse all" : "Expand all"}
            </button>
          )}
        </span>
      </div>

      {visible.length === 0 ? (
        <div className="wl-shell">
          {hasFilters ? (
            <EmptyState icon={Search} title="No group matches these filters.">
              Try a shorter search term, a different provider, or the All groups filter.
            </EmptyState>
          ) : (
            <EmptyState icon={Layers} title="No model groups configured.">
              Groups appear here once a model_list entry exists in this gateway&apos;s config,
              or once an admin creates one.
            </EmptyState>
          )}
        </div>
      ) : (
        <div className="wl-shell">
          {/* Column guide — literally the strides row: the same `.wl-row`
              tracks as every group header and deployment row, so a heading
              cannot drift from the values it names. */}
          <div className="wl-row wl-guide items-center border-b border-[var(--admin-border)] bg-white/[0.012] py-2">
            <span className={`${HEAD} wl-guide-route`}>Model group / route</span>
            <span className={`${HEAD} wl-c-split text-right`}>Split · weight</span>
            <span className={`${HEAD} wl-c-p95 text-right`}>p95</span>
            <span className={`${HEAD} wl-c-live text-right`}>Live</span>
            <span className={`${HEAD} wl-c-wt text-right`}>Wt</span>
            <span className={`${HEAD} wl-c-nei text-right`}>Also in group</span>
          </div>

          <ul className="m-0 list-none p-0">
              {visible.map((g) => {
                const open = !collapsed.has(g.name);
                const panelId = `models-group-${encodeURIComponent(g.name)}`;
                const titleId = `${panelId}-title`;
                const routable = routableDeployments(g.deployments);
                const dupIdents = duplicateDeploymentIdents(g.deployments);
                return (
                  <li key={g.name} className="wl-group border-b border-[var(--admin-border)] last:border-b-0">
                    <GroupHeader
                      g={g}
                      aliases={data.aliases}
                      open={open}
                      panelId={panelId}
                      titleId={titleId}
                      onToggle={() =>
                        setCollapsed((prev) => {
                          const next = new Set(prev);
                          if (next.has(g.name)) next.delete(g.name);
                          else next.add(g.name);
                          return next;
                        })
                      }
                    />
                    <div id={panelId} role="region" aria-labelledby={titleId} hidden={!open}>
                      {g.deployments.length === 0 ? (
                        <p className="wl-meta m-0 px-3 py-3 pl-[33px]">
                          No deployments. This group cannot route any traffic — a client that
                          requests{" "}
                          <code className="font-mono text-[var(--admin-text-muted)]">{g.name}</code>{" "}
                          will be refused.
                        </p>
                      ) : (
                        <ul className="m-0 list-none p-0">
                          {g.deployments.map((d, i) => {
                            const ident = `${d.provider}/${d.model_id}`;
                            return (
                              <RouteRow
                                key={`${ident}#${i}`}
                                d={d}
                                group={g}
                                routable={routable}
                                ambiguous={dupIdents.includes(ident)}
                                editable={editable}
                                pending={pendingIdent === ident}
                                onSave={save}
                              />
                            );
                          })}
                        </ul>
                      )}
                      {dupIdents.length > 0 && (
                        <p
                          role="note"
                          className="m-0 border-t border-amber-400/10 bg-amber-400/[0.04] px-3 py-2 pl-[33px] text-[11.5px] text-amber-300/90"
                        >
                          {dupIdents.length} duplicate pair
                          {dupIdents.length === 1 ? "" : "s"} ({dupIdents.join(", ")}) — the
                          admin API keys weights by provider + model, so each pair can only be
                          weighted as one.
                        </p>
                      )}
                    </div>
                  </li>
                );
              })}
          </ul>
        </div>
      )}

      {/* Legend: the page's one colour register, explained once at the foot. */}
      {visible.length > 0 && (
        <p className="mt-3 flex flex-wrap items-center gap-x-4 gap-y-1 text-[11px] text-[var(--admin-text-dim)]">
          <span className="flex items-center gap-1.5">
            <span className="wl-hue" style={{ backgroundColor: "var(--admin-success)" }} aria-hidden />
            routing
          </span>
          <span className="flex items-center gap-1.5">
            <span
              className="wl-hue"
              style={{ backgroundColor: DEPLOYMENT_STATE_COLOR.probation }}
              aria-hidden
            />
            probation — held while a healthy sibling serves
          </span>
          <span className="flex items-center gap-1.5">
            <span
              className="wl-hue"
              style={{ backgroundColor: DEPLOYMENT_STATE_COLOR.cooling }}
              aria-hidden
            />
            cooling
          </span>
          <span className="flex items-center gap-1.5">
            <span
              className="wl-hue"
              style={{ backgroundColor: DEPLOYMENT_STATE_COLOR.down }}
              aria-hidden
            />
            down
          </span>
          <span className="flex items-center gap-1.5">
            <span className="h-2 w-2 rounded-sm bg-white/20" aria-hidden />
            colour identifies the provider account
          </span>
          {editable && (
            <span className="flex items-center gap-1.5">
              <Link
                to="/console/providers"
                className={`rounded underline underline-offset-2 hover:text-[var(--admin-text)] ${FOCUS_RING}`}
              >
                Manage accounts
              </Link>
            </span>
          )}
        </p>
      )}
    </div>
  );
}

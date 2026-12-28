// ModelsCatalog — public, secret-free model catalog from /public/models.
// No auth required.
//
// Layout follows /guides: an editorial masthead, a sticky control bar, then a
// numbered ledger of model groups with a sticky inspector terminal on desktop.
// The ledger owns the question (which id do I send?); the inspector answers it
// with the routes that id can land on and the exact request to make. On touch
// the inspector is hidden, so the selected row carries its own routes inline.
//
// Colour is spent on one register only — provider identity (`--p`). "Serving
// now" expires into "Not refreshing" after three missed polls and reads
// "Checking" while the first request is in flight or failed.

import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { Link, useSearchParams } from "react-router-dom";
import {
  ArrowRight,
  ArrowUpDown,
  ArrowUpRight,
  Braces,
  Search,
  X,
} from "lucide-react";
import { useQuery } from "@tanstack/react-query";
import { getPublicModels } from "@/api/client";
import {
  aliasDisplayName,
  aliasTarget,
  type ModelAliasEntry,
  type PublicModelGroup,
} from "@/api/types";
import { providerLogo } from "@/lib/provider-logos";
import { providerHue } from "@/lib/provider-hue";
import { GW } from "@/data/guides";
import { CopyButton } from "@/components/guides-shared";
import { Alert } from "@/components/ui";
import type { CSSProperties, ReactNode } from "react";

const FOCUS_RING = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/40";
const FOCUS_RING_SOLID = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/50";

type SortKey = "name" | "routes";

/** Per-row stagger, capped so a long ledger never waits on its tail. */
function enterStyle(i: number): CSSProperties {
  return { ["--i" as string]: String(Math.min(i, 20)) } as CSSProperties;
}

function hueVar(provider: string): CSSProperties {
  return { ["--p" as string]: providerHue(provider) } as CSSProperties;
}

interface AliasChip {
  alias: string;
  dn: string | null;
}

function aliasChipsByGroup(
  aliases: Record<string, string | ModelAliasEntry>,
): Record<string, AliasChip[]> {
  const byGroup: Record<string, AliasChip[]> = {};
  for (const [alias, v] of Object.entries(aliases)) {
    (byGroup[aliasTarget(v)] ??= []).push({ alias, dn: aliasDisplayName(v) });
  }
  return byGroup;
}

// -- small parts --------------------------------------------------------------

/** Paints the query's hits inside a matched string. */
function Hi(props: { text: string; tokens: string[] }) {
  if (props.tokens.length === 0) return <>{props.text}</>;
  const re = new RegExp(
    `(${props.tokens.map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|")})`,
    "ig",
  );
  const parts = props.text.split(re);
  return (
    <>
      {parts.map((part, i) =>
        i % 2 === 1 ? (
          <mark key={i} className="mc-hit">
            {part}
          </mark>
        ) : (
          <span key={i}>{part}</span>
        ),
      )}
    </>
  );
}

/** Provider identity: its badge when one exists, else a letter tile in the
 *  account's own hue. Same mark in the rail, the ledger and the inspector. */
function ProviderMark(props: { name: string; type?: string; className?: string }) {
  const src = providerLogo(props.type);
  return (
    <span
      className={`mc-mark ${props.className ?? ""}`}
      style={hueVar(props.name)}
      aria-hidden
    >
      {src ? (
        <img src={src} alt="" className="size-full object-contain" loading="lazy" />
      ) : (
        <span className="mc-mark-letter">{props.name.slice(0, 1).toUpperCase()}</span>
      )}
    </span>
  );
}

function Aliases(props: { aliases: AliasChip[]; group: string; tokens: string[] }) {
  if (props.aliases.length === 0) return null;
  return (
    <span className="inline-flex flex-wrap items-center gap-1">
      {props.aliases.map((a) => (
        <span
          key={a.alias}
          className="rounded border border-white/[0.1] px-1.5 py-px font-mono text-[10px] text-[var(--admin-text-dim)]"
          title={a.dn ? `${a.dn} (alias → ${props.group})` : `alias → ${props.group}`}
        >
          <Hi text={a.alias} tokens={props.tokens} />
        </span>
      ))}
    </span>
  );
}

function LiveBadge(props: { state: "checking" | "live" | "stale" }) {
  const label =
    props.state === "live"
      ? "Serving now"
      : props.state === "stale"
        ? "Not refreshing"
        : "Checking";
  return (
    <span className={`mc-live${props.state === "live" ? "" : " mc-live-stale"}`} role="status">
      <span className="mc-live-dot" aria-hidden />
      {label}
    </span>
  );
}

// -- inspector ----------------------------------------------------------------

function Inspector(props: { group: PublicModelGroup; aliases: AliasChip[]; tokens: string[] }) {
  const g = props.group;
  const accounts = new Set(g.deployments.map((d) => d.provider)).size;
  const first = g.deployments[0];

  return (
    <div className="mc-ins" style={hueVar(first?.provider ?? g.name)}>
      <div className="mc-ins-bar">
        <span className="mc-ins-dots" aria-hidden>
          <span />
          <span />
          <span />
        </span>
        <span className="mc-ins-path">~/models/{g.name.split("/").pop()}</span>
        <span className="mc-ins-count">
          {g.deployments.length} {g.deployments.length === 1 ? "route" : "routes"}
        </span>
      </div>

      <div key={g.name} className="guides-diff-in p-5">
        <p className="mc-ins-name">
          <Hi text={g.name} tokens={props.tokens} />
        </p>
        <div className="mt-2 flex flex-wrap items-center gap-1.5">
          {props.aliases.length > 0 ? (
            <Aliases aliases={props.aliases} group={g.name} tokens={props.tokens} />
          ) : (
            <span className="font-mono text-[10.5px] uppercase tracking-[0.14em] text-[var(--admin-text-dim)]">
              exact id · no alias
            </span>
          )}
          {accounts > 1 && (
            <span className="font-mono text-[10.5px] text-[var(--admin-text-dim)]">
              · {accounts} accounts
            </span>
          )}
        </div>

        {/* The pipeline, stated once: the id enters, resolves through the
            router, and leaves as one of the accounts below. */}
        <div className="mc-trace" aria-hidden>
          <span className="mc-trace-node mc-trace-in">id</span>
          <span className="mc-trace-line">
            <span className="mc-trace-dot" />
          </span>
          <span className="mc-trace-node">router</span>
          <span className="mc-trace-line">
            <span className="mc-trace-dot mc-trace-dot-2" />
          </span>
          <span className="mc-trace-node mc-trace-out">{accounts} acct</span>
        </div>

        <div className="mt-5">
          <p className="mc-ins-label">Resolves to</p>
          <ul className="mt-2 space-y-1">
            {g.deployments.map((d) => (
              <li
                key={`${d.provider}/${d.model_id}`}
                className="mc-route"
                style={hueVar(d.provider)}
                title={`${d.provider}${d.type ? ` (${d.type})` : ""} → ${d.model_id}`}
              >
                <ProviderMark name={d.provider} type={d.type} />
                <span className="mc-route-prov">
                  <Hi text={d.provider} tokens={props.tokens} />
                </span>
                <span className="mc-route-arrow" aria-hidden>
                  →
                </span>
                <span className="mc-route-id">
                  <Hi text={d.model_id} tokens={props.tokens} />
                </span>
              </li>
            ))}
          </ul>
        </div>

        <div className="mt-5">
          <div className="flex items-center justify-between gap-2">
            <p className="mc-ins-label">Request</p>
            <span className="mc-ins-dialect">OpenAI dialect</span>
          </div>
          <pre
            className="mc-code focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50"
            tabIndex={0}
            role="group"
            aria-label="Example curl request"
          >
            <span className="mc-code-kw">curl</span>{" "}
            <span className="mc-code-url">{GW}/chat/completions</span> \
            {"\n  "}
            <span className="mc-code-flag">-H</span>{" "}
            <span className="mc-code-str">"Authorization: Bearer $WIWI_KEY"</span> \
            {"\n  "}
            <span className="mc-code-flag">-H</span>{" "}
            <span className="mc-code-str">"Content-Type: application/json"</span> \
            {"\n  "}
            <span className="mc-code-flag">-d</span>{" "}
            <span className="mc-code-str">
              {'\'{"model":"'}
              <span className="mc-code-model">{g.name}</span>
              {'","messages":[{"role":"user","content":"hello"}]}\''}
            </span>
          </pre>
        </div>

        <div className="mt-5 flex flex-wrap gap-2">
          <Link
            to="/playground"
            className={`group inline-flex h-11 items-center gap-1.5 rounded-full bg-white px-5 text-[13px] font-semibold text-black transition-transform active:scale-[0.98] ${FOCUS_RING_SOLID}`}
          >
            Open Playground
            <ArrowRight
              size={13}
              className="transition-transform group-hover:translate-x-0.5"
              aria-hidden
            />
          </Link>
          <CopyButton text={g.name} label="Copy id" />
        </div>
      </div>
    </div>
  );
}

// -- ledger -------------------------------------------------------------------

function GroupRow(props: {
  g: PublicModelGroup;
  aliases: AliasChip[];
  tokens: string[];
  index: number;
  selected: boolean;
  onSelect: () => void;
}) {
  const g = props.g;
  const accounts = new Set(g.deployments.map((d) => d.provider)).size;
  const first = g.deployments[0];
  return (
    <li
      className="mc-ledger-row border-t border-white/[0.07]"
      style={hueVar(first?.provider ?? g.name)}
    >
      <button
        type="button"
        id={`mc-row-${g.name}`}
        data-mc-row={g.name}
        data-selected={props.selected ? "true" : undefined}
        aria-current={props.selected ? "true" : undefined}
        onMouseEnter={props.onSelect}
        onFocus={props.onSelect}
        onClick={props.onSelect}
        className={`mc-enter group grid min-h-[68px] w-full grid-cols-[2.1rem_auto_minmax(0,1fr)_auto] items-center gap-3 rounded-lg py-2.5 pl-3 pr-2 text-left transition-colors ${FOCUS_RING}`}
        style={{ ...enterStyle(props.index), ...hueVar(first?.provider ?? g.name) }}
      >
        <span className="mc-row-idx" aria-hidden>
          {String(props.index + 1).padStart(2, "0")}
        </span>

        <span
          className={`transition-[filter,opacity] ${
            props.selected
              ? ""
              : "opacity-60 grayscale group-hover:opacity-100 group-hover:grayscale-0 group-focus-visible:opacity-100 group-focus-visible:grayscale-0"
          }`}
        >
          <span className="mc-glyph" style={hueVar(first?.provider ?? g.name)}>
            <ProviderMark name={first?.provider ?? g.name} type={first?.type} />
            {accounts > 1 && <span className="mc-glyph-more">+{accounts - 1}</span>}
          </span>
        </span>

        <span className="min-w-0">
          <span
            className={`mc-row-name transition-[color,transform] duration-200 ${
              props.selected
                ? "text-white motion-safe:translate-x-0.5"
                : "text-[var(--admin-text-muted)]"
            }`}
          >
            <Hi text={g.name} tokens={props.tokens} />
          </span>
          <span className="mt-1 flex flex-wrap items-center gap-1.5">
            <Aliases aliases={props.aliases} group={g.name} tokens={props.tokens} />
            <code className="mc-row-line lg:hidden">
              + {g.deployments.length} {g.deployments.length === 1 ? "route" : "routes"}
              {accounts > 1 && ` · ${accounts} acct`}
            </code>
          </span>
        </span>

        <span className="flex items-center gap-3 font-mono text-[11px] text-[var(--admin-text-dim)]">
          <span className="hidden whitespace-nowrap sm:inline">
            {g.deployments.length} {g.deployments.length === 1 ? "route" : "routes"}
          </span>
          <ArrowUpRight
            size={16}
            className={`transition-[color,transform] ${
              props.selected
                ? "text-white motion-safe:-translate-y-0.5 motion-safe:translate-x-0.5"
                : ""
            }`}
            aria-hidden
          />
        </span>
      </button>

      {/* Touch: no inspector, so the selected row states its own routes. */}
      {props.selected && (
        <ul className="mb-2 ml-9 mr-2 space-y-1 lg:hidden">
          {g.deployments.map((d) => (
            <li
              key={`${d.provider}/${d.model_id}`}
              className="mc-route"
              style={hueVar(d.provider)}
            >
              <ProviderMark name={d.provider} type={d.type} />
              <span className="mc-route-prov">{d.provider}</span>
              <span className="mc-route-arrow" aria-hidden>
                →
              </span>
              <span className="mc-route-id">{d.model_id}</span>
            </li>
          ))}
        </ul>
      )}
    </li>
  );
}

// -- page ---------------------------------------------------------------------

export function ModelsCatalogPage() {
  const query = useQuery({
    queryKey: ["public-models"],
    queryFn: getPublicModels,
    refetchInterval: 30_000,
  });
  const [params, setParams] = useSearchParams();
  const [stale, setStale] = useState(false);
  const [announce, setAnnounce] = useState("");
  const [quietSince, setQuietSince] = useState(() => Date.now());
  const announcedRef = useRef(false);
  const searchRef = useRef<HTMLInputElement>(null);

  // Filters live in the URL, so a narrowed catalog is linkable and survives
  // back/forward — the same behaviour as /guides.
  const q = params.get("q") ?? "";
  const provider = params.get("p");
  const sort: SortKey = params.get("s") === "routes" ? "routes" : "name";
  const filtering = q.trim() !== "" || provider !== null;

  const patch = (next: Record<string, string | null>) => {
    const p = new URLSearchParams(params);
    for (const [k, v] of Object.entries(next)) {
      if (v) p.set(k, v);
      else p.delete(k);
    }
    setParams(p, { replace: true });
  };

  useEffect(() => {
    if (!query.isSuccess) return;
    setQuietSince(Date.now());
    setStale(false);
    if (announcedRef.current) setAnnounce("Model catalog refreshed");
    announcedRef.current = true;
  }, [query.dataUpdatedAt, query.isSuccess]);

  useEffect(() => {
    const id = window.setInterval(() => {
      if (Date.now() - quietSince > 90_000) setStale(true);
    }, 15_000);
    return () => window.clearInterval(id);
  }, [quietSince]);

  // "/" focuses search, unless the user is already typing somewhere.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "/" || e.metaKey || e.ctrlKey || e.altKey) return;
      const t = e.target as HTMLElement | null;
      const tag = t?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || t?.isContentEditable) return;
      e.preventDefault();
      searchRef.current?.focus();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const groups = useMemo(() => query.data?.groups ?? [], [query.data]);
  const aliases = useMemo(() => query.data?.aliases ?? {}, [query.data]);
  const aliasChips = useMemo(() => aliasChipsByGroup(aliases), [aliases]);
  const tokens = useMemo(() => q.toLowerCase().split(/\s+/).filter(Boolean), [q]);

  // A group counts once per account, so a provider's number equals the rows
  // it yields when selected.
  const providerCounts = useMemo(() => {
    const counts = new Map<string, { n: number; type?: string }>();
    for (const g of groups) {
      const seen = new Set<string>();
      for (const d of g.deployments) {
        if (seen.has(d.provider)) continue;
        seen.add(d.provider);
        const cur = counts.get(d.provider);
        counts.set(d.provider, { n: (cur?.n ?? 0) + 1, type: cur?.type ?? d.type });
      }
    }
    return [...counts.entries()].sort((a, b) => b[1].n - a[1].n || a[0].localeCompare(b[0]));
  }, [groups]);

  const filtered = useMemo(() => {
    const rows = groups.filter((g) => {
      if (provider && !g.deployments.some((d) => d.provider === provider)) return false;
      if (tokens.length === 0) return true;
      const hay = [
        g.name,
        ...(aliasChips[g.name] ?? []).map((a) => a.alias),
        ...g.deployments.map((d) => `${d.provider} ${d.model_id}`),
      ]
        .join(" ")
        .toLowerCase();
      return tokens.every((t) => hay.includes(t));
    });
    rows.sort(
      sort === "routes"
        ? (a, b) => b.deployments.length - a.deployments.length || a.name.localeCompare(b.name)
        : (a, b) => a.name.localeCompare(b.name),
    );
    return rows;
  }, [groups, provider, tokens, sort, aliasChips]);

  // Selection survives filtering when it can; otherwise it falls to the top.
  const [selName, setSelName] = useState<string | null>(null);
  const selected = filtered.find((g) => g.name === selName) ?? filtered[0];

  const routeCount = useMemo(() => groups.reduce((n, g) => n + g.deployments.length, 0), [groups]);
  const aliasCount = Object.keys(aliases).length;
  const loaded = !query.isLoading && !query.error && groups.length > 0;
  const liveState = !loaded ? "checking" : stale ? "stale" : "live";
  const countLabel = `${filtering ? `${filtered.length} of ${groups.length}` : groups.length} groups`;

  // Movement is anchored on the focused row, not on the last state update —
  // focus can land on a row mid-batch, and a stale anchor would skip it.
  const moveSelection = (from: string | null, delta: number | "first" | "last") => {
    if (!filtered.length) return;
    const current = filtered.findIndex((g) => g.name === from);
    const base = current < 0 ? 0 : current;
    const idx =
      delta === "first"
        ? 0
        : delta === "last"
          ? filtered.length - 1
          : Math.min(filtered.length - 1, Math.max(0, base + delta));
    const next = filtered[idx];
    setSelName(next.name);
    window.requestAnimationFrame(() =>
      document.getElementById(`mc-row-${next.name}`)?.focus(),
    );
  };

  const onLedgerKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement;
    if (!target.closest("[data-mc-row]")) return;
    const keys: Record<string, number | "first" | "last"> = {
      ArrowDown: 1,
      ArrowUp: -1,
      Home: "first",
      End: "last",
    };
    const action = keys[e.key];
    if (action === undefined) return;
    e.preventDefault();
    moveSelection(target.closest<HTMLElement>("[data-mc-row]")?.dataset.mcRow ?? null, action);
  };

  let body: ReactNode;
  if (query.isLoading) {
    body = (
      <ul aria-busy="true" aria-label="Loading the model catalog" className="border-t border-white/[0.07]">
        {[0, 1, 2, 3, 4].map((i) => (
          <li key={i} className="border-b border-white/[0.07] px-2 py-5" aria-hidden>
            <span
              className="admin-skeleton block h-3.5 rounded"
              style={{ width: `${9 + ((i * 7) % 16)}rem`, maxWidth: "100%" }}
            />
            <span className="admin-skeleton mt-3 block h-3 w-40 max-w-full rounded" />
          </li>
        ))}
      </ul>
    );
  } else if (query.error) {
    body = (
      <Alert
        tone="danger"
        title="The catalog could not be loaded"
        action={
          <button
            type="button"
            onClick={() => void query.refetch()}
            className="admin-btn admin-btn-ghost min-h-11"
          >
            Retry
          </button>
        }
      >
        {query.error.message}
      </Alert>
    );
  } else if (groups.length === 0) {
    body = (
      <div className="py-20 text-center">
        <p className="text-[clamp(1.4rem,3vw,2rem)] font-semibold tracking-[-0.03em] text-[var(--admin-text)]">
          No model groups yet.
        </p>
        <p className="mx-auto mt-3 max-w-sm text-[13.5px] text-[var(--admin-text-muted)]">
          Add <span className="font-mono">model_list</span> entries to{" "}
          <span className="font-mono">wiwi.yaml</span> and they appear here on the next load.
        </p>
      </div>
    );
  } else if (filtered.length === 0) {
    body = (
      <div className="py-20 text-center">
        <p className="text-[clamp(1.4rem,3vw,2rem)] font-semibold tracking-[-0.03em] text-[var(--admin-text)]">
          Nothing for “{q.trim() || provider}”.
        </p>
        <p className="mx-auto mt-3 max-w-sm text-[13.5px] text-[var(--admin-text-muted)]">
          Any id the gateway serves can be sent as-is. Try a prefix like{" "}
          <span className="font-mono">claude</span> or an account name.
        </p>
        <button
          type="button"
          onClick={() => patch({ q: null, p: null })}
          className={`mt-6 inline-flex min-h-11 items-center rounded-full border border-white/15 px-5 text-[13px] font-medium text-[var(--admin-text)] transition-colors hover:border-white/40 ${FOCUS_RING}`}
        >
          Clear filters
        </button>
      </div>
    );
  } else {
    body = (
      <ul className="m-0 list-none p-0">
        {filtered.map((g, i) => (
          <GroupRow
            key={g.name}
            g={g}
            aliases={aliasChips[g.name] ?? []}
            tokens={tokens}
            index={i}
            selected={selected?.name === g.name}
            onSelect={() => setSelName(g.name)}
          />
        ))}
      </ul>
    );
  }

  return (
    <div className="mx-auto max-w-6xl pb-24">
      {/* ── masthead ── */}
      <header className="scroll-reveal border-b border-white/[0.07] pb-10 pt-6 sm:pt-8">
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
          <LiveBadge state={liveState} />
          <p className="font-mono text-[11px] uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">
            {loaded ? (
              <>
                {groups.length} groups · {routeCount} routes · {providerCounts.length} accounts
                {aliasCount > 0 && ` · ${aliasCount} ${aliasCount === 1 ? "alias" : "aliases"}`}
              </>
            ) : (
              <>Model catalog</>
            )}
          </p>
        </div>

        <h1 className="mt-6 max-w-4xl text-[clamp(2.6rem,7.5vw,5.4rem)] font-bold leading-[0.92] tracking-[-0.055em] text-[var(--admin-text)]">
          One id.
          <br />
          <span className="bg-gradient-to-r from-white/70 to-white/20 bg-clip-text text-transparent">
            Any account.
          </span>
        </h1>
        <p className="mt-6 max-w-2xl text-[15px] leading-relaxed text-[var(--admin-text-muted)]">
          Every id this gateway serves and the account each route lands on. Same list as{" "}
          <code className="font-mono text-[13.5px] text-[var(--admin-text)]">GET /v1/models</code>,
          no key needed. Send the id exactly as written; aliases resolve before the router picks
          an account.
        </p>

        <div className="mt-8 flex flex-wrap items-center gap-2.5">
          <Link
            to="/playground"
            className={`group inline-flex h-11 items-center gap-2 rounded-full bg-white px-6 text-[14px] font-semibold text-black transition-transform active:scale-[0.98] ${FOCUS_RING_SOLID}`}
          >
            Open Playground
            <ArrowRight
              size={15}
              className="transition-transform group-hover:translate-x-0.5"
              aria-hidden
            />
          </Link>
          <Link
            to="/v1/models"
            className={`inline-flex h-11 items-center gap-1.5 rounded-full border border-white/15 px-5 text-[13px] font-medium text-[var(--admin-text)] transition-colors hover:border-white/40 ${FOCUS_RING}`}
          >
            <Braces size={14} aria-hidden />
            Raw JSON
          </Link>
          <span className="sr-only" aria-live="polite">
            {countLabel}
            {announce ? ` — ${announce}` : ""}
          </span>
        </div>
        {!loaded && !query.isLoading && !query.error && (
          <p className="mt-4 font-mono text-[10.5px] uppercase tracking-[0.16em] text-[var(--admin-text-dim)]">
            catalog unavailable
          </p>
        )}
      </header>

      {/* ── controls: provider facet, sort, search — sticky on desktop only,
             because a three-row sticky bar would eat half a phone viewport ── */}
      {loaded && (
        <div className="z-30 -mx-1 border-b border-white/[0.07] bg-[#000000d9] px-1 backdrop-blur-xl lg:sticky lg:top-[80px]">
          <div className="flex flex-col gap-2 py-2.5 sm:flex-row sm:items-center sm:gap-3">
            <nav
              aria-label="Filter by provider account"
              className="-mx-1 flex min-w-0 gap-2 overflow-x-auto px-1 py-0.5"
            >
              <button
                type="button"
                aria-pressed={provider === null}
                onClick={() => patch({ p: null })}
                className={`inline-flex h-11 shrink-0 items-center gap-1.5 rounded-full border px-4 text-[13px] font-medium transition-colors ${FOCUS_RING} ${
                  provider === null
                    ? "border-white bg-white text-black"
                    : "border-white/[0.12] text-[var(--admin-text-muted)] hover:border-white/30 hover:text-[var(--admin-text)]"
                }`}
              >
                All providers
                <sup className="font-mono text-[9.5px] font-normal opacity-70">
                  {groups.length}
                </sup>
              </button>
              {providerCounts.map(([p, info]) => {
                const on = provider === p;
                return (
                  <button
                    key={p}
                    type="button"
                    aria-pressed={on}
                    onClick={() => patch({ p: on ? null : p })}
                    className={`inline-flex h-11 shrink-0 items-center gap-2 rounded-full border px-3.5 text-[13px] font-medium transition-colors ${FOCUS_RING} ${
                      on
                        ? "border-white bg-white text-black"
                        : "border-white/[0.12] text-[var(--admin-text-muted)] hover:border-white/30 hover:text-[var(--admin-text)]"
                    }`}
                    style={hueVar(p)}
                  >
                    <ProviderMark name={p} type={info.type} className="mc-mark-chip" />
                    <span className="max-w-[9rem] truncate">{p}</span>
                    <span className="font-mono text-[10px] tabular-nums opacity-60">{info.n}</span>
                  </button>
                );
              })}
            </nav>

            <div className="flex items-center gap-2">
              <div
                className="flex items-center gap-1 sm:shrink-0"
                role="group"
                aria-label="Sort the catalog"
              >
                <button
                  type="button"
                  aria-pressed={sort === "name"}
                  onClick={() => patch({ s: sort === "name" ? "routes" : "name" })}
                  className={`inline-flex h-11 shrink-0 items-center gap-1.5 rounded-full border px-3 text-[12px] transition-colors ${FOCUS_RING} ${
                    sort === "routes"
                      ? "border-white/30 bg-white/[0.06] text-white"
                      : "border-transparent text-[var(--admin-text-dim)] hover:bg-white/[0.04] hover:text-[var(--admin-text)]"
                  }`}
                  aria-label={
                    sort === "name"
                      ? "Sorted by group name — switch to sorting by route count"
                      : "Sorted by route count — switch to sorting by group name"
                  }
                >
                  <ArrowUpDown size={12} aria-hidden />
                  {sort === "name" ? "Name" : "Routes"}
                </button>
              </div>

              <span
                className="font-mono text-[10.5px] tabular-nums text-[var(--admin-text-dim)]"
                aria-hidden
              >
                {filtered.length}/{groups.length}
              </span>
              {filtering && (
                <button
                  type="button"
                  onClick={() => patch({ q: null, p: null })}
                  className="inline-flex h-11 items-center rounded-full px-2 text-[12px] text-[var(--admin-text-dim)] underline-offset-4 hover:text-white hover:underline"
                >
                  Reset
                </button>
              )}
            </div>

            <label className="relative flex h-11 min-w-0 items-center gap-2 rounded-full border border-white/[0.12] bg-white/[0.02] pl-4 pr-3 focus-within:border-white/40 sm:ml-auto sm:w-64 lg:w-72">
              <Search
                size={14}
                className="pointer-events-none shrink-0 text-[var(--admin-text-dim)]"
                aria-hidden
              />
              <input
                ref={searchRef}
                type="search"
                value={q}
                onChange={(e) => patch({ q: e.target.value || null })}
                onKeyDown={(e) => {
                  if (e.key !== "Escape") return;
                  if (q !== "") patch({ q: null });
                  else e.currentTarget.blur();
                }}
                placeholder="Search id, alias, account"
                aria-label="Search the model catalog"
                className="h-full min-h-11 w-full min-w-0 bg-transparent text-[13px] text-[var(--admin-text)] placeholder:text-[var(--admin-text-dim)] focus:outline-none"
              />
              {q ? (
                <button
                  type="button"
                  onClick={() => patch({ q: null })}
                  aria-label="Clear search"
                  className="flex h-11 w-11 shrink-0 items-center justify-center rounded-full text-[var(--admin-text-dim)] hover:text-white"
                >
                  <X size={14} aria-hidden />
                </button>
              ) : (
                <kbd
                  className="hidden shrink-0 font-mono text-[11px] text-[var(--admin-text-dim)] sm:block"
                  aria-hidden
                >
                  /
                </kbd>
              )}
            </label>
          </div>
        </div>
      )}

      {/* ── ledger + inspector ── */}
      <div
        className={
          loaded && selected
            ? "grid gap-10 pt-8 lg:grid-cols-[minmax(0,1fr)_400px]"
            : "pt-8"
        }
      >
        <div aria-live="polite" className="min-w-0" onKeyDown={onLedgerKeyDown}>
          {body}
          {loaded && filtered.length > 0 && (
            <p className="mt-6 hidden font-mono text-[10.5px] text-[var(--admin-text-dim)] lg:block" aria-hidden>
              ↑ ↓ browse · Enter selects · / searches
            </p>
          )}
        </div>

        {loaded && selected && (
          <aside aria-label="Model preview" className="hidden lg:block">
            <div className="sticky top-[168px]">
              <Inspector
                group={selected}
                aliases={aliasChips[selected.name] ?? []}
                tokens={tokens}
              />
            </div>
          </aside>
        )}
      </div>

      {/* ── closing: the universal fallback ── */}
      {loaded && (
        <section aria-labelledby="mc-cta" className="scroll-reveal mt-20 border-t border-white/[0.07] pt-14">
          <p className="font-mono text-[11px] uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">
            Missing a model?
          </p>
          <h2
            id="mc-cta"
            className="mt-4 max-w-3xl text-[clamp(1.8rem,4vw,3rem)] font-bold leading-[1.05] tracking-[-0.045em] text-[var(--admin-text)]"
          >
            If the gateway has it, <span className="font-mono text-emerald-300">model</span> is the
            whole story.
          </h2>
          <div className="mt-8 flex flex-wrap items-center gap-3">
            <Link
              to="/docs"
              className={`group inline-flex h-11 items-center gap-2 rounded-full bg-white px-6 text-[14px] font-semibold text-black transition-transform active:scale-[0.98] ${FOCUS_RING_SOLID}`}
            >
              Read the docs
              <ArrowRight
                size={15}
                className="transition-transform group-hover:translate-x-0.5"
                aria-hidden
              />
            </Link>
            <CopyButton text={`${GW}/chat/completions`} label="Copy base URL" />
            <Link
              to="/contact"
              className="ml-1 inline-flex min-h-11 items-center text-[14px] text-[var(--admin-text-muted)] underline-offset-4 hover:text-white hover:underline"
            >
              Request a model
            </Link>
          </div>
        </section>
      )}
    </div>
  );
}

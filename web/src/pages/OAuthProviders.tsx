// Connected accounts — the single place to add and manage every OAuth-backed
// provider account this gateway holds: Hermes (Nous Portal).
//
// The provider keeps its own flow: Hermes uses RFC 8628 device authorization.
// The tab bar switches providers by URL, so a refresh or a deep link lands on
// the same panel. Panels stay mounted while hidden so an in-progress sign-in
// survives a tab switch: Hermes polls a server-side session, and unmounting
// the panel would abandon that loop mid-approval.
import { useRef } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";
import { useQuery } from "@tanstack/react-query";
import {
  ArrowLeft,
  ArrowRight,
  Hexagon,
  Link2,
  RefreshCw,
} from "lucide-react";
import { getProviders } from "@/api/client";
import {
  Alert,
  Badge,
  Button,
  Card,
  CardHeader,
  PageHeader,
} from "@/components/ui";
import { HermesOAuthPanel } from "@/pages/HermesOAuth";

// -- provider chooser / provider page ------------------------------------------

type OAuthTab = "hermes";

const OAUTH_TABS: {
  id: OAuthTab;
  label: string;
  icon: typeof Link2;
  blurb: string;
}[] = [
  {
    id: "hermes",
    label: "Hermes",
    icon: Hexagon,
    blurb:
      "Sign in to Nous Portal with the device-code flow. No API key is needed — the account is created when you approve the sign-in.",
  },
];

function normalizeTab(value: string | undefined): OAuthTab | null {
  const v = (value ?? "").toLowerCase();
  const match = OAUTH_TABS.find((t) => t.id === v);
  return match ? match.id : null;
}

function useOAuthCounts() {
  const providersQ = useQuery({
    queryKey: ["providers"],
    queryFn: getProviders,
    refetchInterval: 15_000,
  });
  const providers = providersQ.data?.providers ?? [];
  const counts: Record<OAuthTab, number> = {
    hermes: providers
      .filter((p) => p.provider_type === "hermes")
      .reduce((n, p) => n + p.keys.length, 0),
  };
  return { providersQ, counts };
}

/** The landing page at /console/oauth — an explicit provider choice. Each card
 *  opens /console/oauth/<provider>. */
export function OAuthProvidersPage() {
  const { providersQ, counts } = useOAuthCounts();

  return (
    <div>
      <PageHeader
        title="Connected accounts"
        subtitle="Choose an OAuth provider to add or manage its accounts"
      />

      {providersQ.isError && (
        <Alert
          tone="danger"
          title="Could not load accounts"
          action={
            <Button
              variant="ghost"
              className="min-h-11"
              disabled={providersQ.isFetching}
              onClick={() => void providersQ.refetch()}
            >
              <RefreshCw
                size={14}
                aria-hidden
                className={`motion-reduce:animate-none ${providersQ.isFetching ? "animate-spin" : ""}`}
              />
              Retry
            </Button>
          }
        >
          {providersQ.error.message}
        </Alert>
      )}

      <div className="admin-stagger grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-3">
        {OAUTH_TABS.map((t) => {
          const Icon = t.icon;
          const count = counts[t.id];
          return (
            <Card key={t.id} className="flex flex-col">
              <CardHeader
                title={
                  <span className="flex items-center gap-2">
                    <Icon
                      size={15}
                      className="shrink-0 text-[var(--admin-text-muted)]"
                      aria-hidden
                    />
                    {t.label}
                  </span>
                }
                right={
                  <Badge tone={count > 0 ? "green" : "gray"}>
                    {count} account{count !== 1 ? "s" : ""}
                  </Badge>
                }
              />
              <div className="flex flex-1 flex-col gap-4 px-5 pb-5 pt-4">
                <p className="text-[12px] leading-relaxed text-[var(--admin-text-muted)]">
                  {t.blurb}
                </p>
                <div className="mt-auto">
                  <Link to={`/console/oauth/${t.id}`} className="inline-flex">
                    <Button className="min-h-11">
                      Open {t.label}
                      <ArrowRight size={14} aria-hidden />
                    </Button>
                  </Link>
                </div>
              </div>
            </Card>
          );
        })}
      </div>
    </div>
  );
}

/** One provider's accounts at /console/oauth/<provider>. The tab bar switches
 *  providers by URL, so a refresh or a deep link lands on the same panel. */
export function OAuthProviderPage() {
  const { provider } = useParams();
  const navigate = useNavigate();
  const tab = normalizeTab(provider);
  const tabsRef = useRef<HTMLDivElement>(null);
  const { counts } = useOAuthCounts();

  // Arrow keys move between tabs and activate on move; Home/End jump to the
  // ends. Tab itself leaves the group, matching the tabs pattern used in the
  // Playground.
  const onTabKeyDown = (e: React.KeyboardEvent) => {
    const keys = ["ArrowLeft", "ArrowRight", "Home", "End"];
    if (!keys.includes(e.key) || !tab) return;
    e.preventDefault();
    const idx = OAUTH_TABS.findIndex((t) => t.id === tab);
    const next =
      e.key === "Home"
        ? 0
        : e.key === "End"
          ? OAUTH_TABS.length - 1
          : e.key === "ArrowLeft"
            ? (idx - 1 + OAUTH_TABS.length) % OAUTH_TABS.length
            : (idx + 1) % OAUTH_TABS.length;
    const target = OAUTH_TABS[next];
    if (!target) return;
    navigate(`/console/oauth/${target.id}`);
    requestAnimationFrame(() => {
      tabsRef.current
        ?.querySelector<HTMLButtonElement>(`[data-tab="${target.id}"]`)
        ?.focus();
    });
  };

  if (!tab) {
    return (
      <div>
        <PageHeader
          title="Connected accounts"
          subtitle={`Unknown OAuth provider “${provider ?? ""}”.`}
        />
        <Link to="/console/oauth">
          <Button variant="outline" className="min-h-11">
            <ArrowLeft size={14} aria-hidden /> Choose a provider
          </Button>
        </Link>
      </div>
    );
  }

  return (
    <div>
      <PageHeader
        title="Connected accounts"
        subtitle="Hermes accounts — choose a provider"
        right={
          <Link to="/console/oauth">
            <Button variant="ghost" className="min-h-11">
              <ArrowLeft size={14} aria-hidden /> All providers
            </Button>
          </Link>
        }
      />

      <div
        ref={tabsRef}
        role="tablist"
        aria-label="OAuth provider"
        onKeyDown={onTabKeyDown}
        className="inline-flex max-w-full items-center gap-1 overflow-x-auto rounded-xl border border-[var(--admin-border)] bg-white/[0.02] p-1"
      >
        {OAUTH_TABS.map((t) => {
          const active = t.id === tab;
          const Icon = t.icon;
          return (
            <button
              key={t.id}
              type="button"
              role="tab"
              id={`oauth-tab-${t.id}`}
              data-tab={t.id}
              aria-selected={active}
              aria-controls={`oauth-panel-${t.id}`}
              tabIndex={active ? 0 : -1}
              onClick={() => navigate(`/console/oauth/${t.id}`)}
              className={`flex min-h-11 shrink-0 items-center gap-1.5 rounded-lg px-3.5 text-[12px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400/50 ${
                active
                  ? "bg-white/[0.09] text-[var(--admin-text)] shadow-sm"
                  : "text-[var(--admin-text-muted)] hover:text-[var(--admin-text)]"
              }`}
            >
              <Icon
                size={13}
                aria-hidden
                className={active ? "text-blue-300" : "text-[var(--admin-text-dim)]"}
              />
              {t.label}
              <span
                className={`ml-0.5 rounded px-1.5 py-0.5 font-mono text-[10px] tabular-nums ${
                  active
                    ? "bg-white/[0.08] text-[var(--admin-text)]"
                    : "bg-white/[0.03] text-[var(--admin-text-dim)]"
                }`}
              >
                {counts[t.id]}
              </span>
            </button>
          );
        })}
      </div>

      <div className="mt-5">
        <div
          role="tabpanel"
          id="oauth-panel-hermes"
          aria-labelledby="oauth-tab-hermes"
          hidden={tab !== "hermes"}
        >
          <HermesOAuthPanel />
        </div>
      </div>
    </div>
  );
}

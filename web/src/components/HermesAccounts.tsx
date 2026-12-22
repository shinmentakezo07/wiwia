// Hermes (Nous Portal) account pool — shared by /console/hermes-oauth and the
// provider detail page so both render the same per-account rows.
//
// A wiwi provider pool can hold several Nous identities (one per pool key,
// AUDIT #427), so `/admin/hermes/oauth/status` answers with a *list*. Each
// managed account has its own access token, its own rotating refresh token and
// its own rate-limit bucket, which is why Refresh/Disconnect are per-account:
// `hermesRefresh(name, keyLabel)` / `hermesDisconnect(name, keyLabel)` forward
// the pool-key label the server uses to pick the target.
//
// The data hooks (status query, per-account actions, expiry formatting) live
// in `./hermes-hooks.ts`; this file is components only.

import { Loader2, RefreshCcw, Unlink } from "lucide-react";
import { Link } from "react-router-dom";
import type { HermesAccountStatus } from "@/api/types";
import { Badge, Button } from "@/components/ui";
import { fmtHermesExpiry } from "./hermes-hooks";
import type { HermesAccountActions } from "./hermes-hooks";

/** One account: identity, expiry, refresh-token state, per-account actions.
 *  Unmanaged keys (a raw Nous API key, not an OAuth grant) get no actions —
 *  a disabled button would hide its reason behind hover, and there is nothing
 *  for the server to refresh or disconnect anyway. */
function HermesAccountRow(props: {
  a: HermesAccountStatus;
  actions: HermesAccountActions;
  disconnectVariant: "ghost" | "danger";
  provider: string;
  onRequestDisconnect?: (keyLabel: string) => void;
}) {
  const { a, actions } = props;
  const busy = actions.pending?.keyLabel === a.key_label ? actions.pending.kind : null;
  const name = a.managed ? a.label || a.key_label : a.key_label;

  return (
    /* Stacked (never side-by-side): the console lays these cards out three
       across, so a container can be ~390 px wide even on a desktop viewport —
       a viewport `sm:` split would collide the actions with a long account
       email there. */
    <div className="flex flex-col gap-2">
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          <Link
            to={`/console/oauth/${encodeURIComponent(props.provider)}/${encodeURIComponent(a.key_label)}`}
            className="min-w-0 break-words text-[13px] font-medium text-[var(--admin-text)] transition-colors hover:text-blue-400 focus-visible:text-blue-400"
          >
            {name}
          </Link>
          {a.managed ? (
            a.needs_refresh ? (
              <Badge tone="amber" title="Expired or within the 120 s refresh lead — refresh it or wait for the sweeper.">
                expires soon
              </Badge>
            ) : (
              <Badge tone="green">connected</Badge>
            )
          ) : (
            <Badge tone="gray" title="Pool key holds a raw Nous API key, not an OAuth grant.">
              unmanaged
            </Badge>
          )}
        </div>
        {name !== a.key_label && (
          <code className="mt-0.5 block break-all font-mono text-[11px] text-[var(--admin-text-dim)]">
            {a.key_label}
          </code>
        )}
        <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[12px] text-[var(--admin-text-muted)]">
          {a.managed ? (
            <>
              <span>
                Token expires{" "}
                <span className="font-mono tabular-nums text-[var(--admin-text-dim)]">
                  {fmtHermesExpiry(a.expires_at)}
                </span>
              </span>
              <span>
                {a.has_refresh_token
                  ? "refresh token stored"
                  : "no refresh token — reconnect to restore auto-refresh"}
              </span>
            </>
          ) : (
            <span>Usable for inference, never auto-refreshed.</span>
          )}
        </div>
      </div>

      {a.managed && (
        <div className="flex flex-wrap gap-2">
          {a.has_refresh_token && (
            <Button
              variant="outline"
              className="min-h-11"
              disabled={busy !== null}
              onClick={() => actions.refresh(a.key_label)}
            >
              {busy === "refresh" ? (
                <Loader2 size={14} className="animate-spin motion-reduce:animate-none" />
              ) : (
                <RefreshCcw size={14} />
              )}
              Refresh
            </Button>
          )}
          {a.managed && (
            <Button
              variant={props.disconnectVariant}
              className="min-h-11"
              disabled={busy !== null}
              onClick={() =>
                props.onRequestDisconnect
                  ? props.onRequestDisconnect(a.key_label)
                  : actions.disconnect(a.key_label)
              }
            >
              {busy === "disconnect" ? (
                <Loader2 size={14} className="animate-spin motion-reduce:animate-none" />
              ) : (
                <Unlink size={14} />
              )}
              Disconnect
            </Button>
          )}
        </div>
      )}
    </div>
  );
}

/** One row per pool key. A single-account pool renders borderless, matching
 *  the flat card this replaced; several accounts each get their own framed row
 *  that stacks on narrow viewports instead of overflowing. */
export function HermesAccountList(props: {
  accounts: HermesAccountStatus[];
  actions: HermesAccountActions;
  /** Provider name — each account row links to its OAuth edit page. */
  provider: string;
  disconnectVariant?: "ghost" | "danger";
  /** Provider detail confirms a disconnect in a dialog; the console acts
   *  immediately, as its card has always done. */
  onRequestDisconnect?: (keyLabel: string) => void;
}) {
  const accounts = props.accounts ?? [];
  if (accounts.length === 0) {
    return (
      <p className="text-[12px] text-[var(--admin-text-muted)]">
        This provider has no pool keys, so there is nothing to authenticate.
      </p>
    );
  }
  const multi = accounts.length > 1;
  return (
    <div className={multi ? "space-y-2" : undefined}>
      {accounts.map((a, i) => (
        <div
          key={`${a.key_label}-${i}`}
          className={multi
            ? "rounded-lg border border-[var(--admin-border)] bg-white/[0.01] p-3"
            : undefined}
        >
          <HermesAccountRow
            a={a}
            actions={props.actions}
            provider={props.provider}
            disconnectVariant={props.disconnectVariant ?? "ghost"}
            onRequestDisconnect={props.onRequestDisconnect}
          />
        </div>
      ))}
    </div>
  );
}
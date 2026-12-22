// Hermes (Nous Portal) account hooks — the data half of the shared account
// pool UI (`components/HermesAccounts.tsx` holds the rendering half, so
// consumers that only need the queries don't pull components in).
//
// A wiwi provider pool can hold several Nous identities (one per pool key,
// AUDIT #427), so `/admin/hermes/oauth/status` answers with a *list*. Refresh
// and Disconnect are per-account: `hermesRefresh(name, keyLabel)` /
// `hermesDisconnect(name, keyLabel)` forward the pool-key label the server
// uses to pick the target.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { hermesDisconnect, hermesRefresh, hermesStatus } from "@/api/client";

/** Epoch *seconds* → "Mar 4, 2027 (181d)". ``expires_at`` is absolute seconds
 *  (wiwi/providers/hermes_oauth.compute_expires_at), hence the ×1000. */
export function fmtHermesExpiry(epoch: number | null | undefined): string {
  if (!epoch) return "unknown";
  const ms = epoch * 1000;
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "unknown";
  const days = (ms - Date.now()) / 86_400_000;
  const rel = days >= 1
    ? `${Math.floor(days)}d`
    : `${Math.max(0, Math.floor(days * 24))}h`;
  return `${d.toLocaleDateString()} (${rel})`;
}

export function useHermesStatusQuery(provider: string) {
  return useQuery({
    queryKey: ["hermes-oauth-status", provider],
    queryFn: () => hermesStatus(provider),
    refetchInterval: 30_000,
    retry: 1,
  });
}

export type HermesAccountActions = {
  refresh: (keyLabel: string) => void;
  disconnect: (keyLabel?: string) => void;
  /** Which (action, key_label) is in flight — used to spin only that row. */
  pending: { kind: "refresh" | "disconnect"; keyLabel: string } | null;
};

export function useHermesAccountActions(
  provider: string,
  opts: {
    /** Set the page error (null clears it). */
    onError: (m: string | null) => void;
    /** Human confirmation, e.g. the ``disconnected`` count. */
    onNotice?: (m: string) => void;
    /** Runs after a successful disconnect (closes a confirm dialog). */
    onDisconnected?: () => void;
  },
): HermesAccountActions {
  const qc = useQueryClient();

  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: ["hermes-oauth-status", provider] });
    void qc.invalidateQueries({ queryKey: ["providers"] });
  };

  const refresh = useMutation({
    mutationFn: (keyLabel: string) => hermesRefresh(provider, keyLabel),
    onSuccess: (d, keyLabel) => {
      opts.onError(null);
      opts.onNotice?.(
        `Refreshed ${d.key_label ?? keyLabel} — new token expires ${fmtHermesExpiry(d.expires_at)}.`,
      );
      invalidate();
    },
    onError: (e) => opts.onError(e.message),
  });

  // No ``keyLabel`` = whole pool: the server drops every managed account.
  const disconnect = useMutation({
    mutationFn: (keyLabel?: string) => hermesDisconnect(provider, keyLabel),
    onSuccess: (d, keyLabel) => {
      opts.onError(null);
      opts.onNotice?.(
        keyLabel
          ? `Disconnected ${d.disconnected} account${d.disconnected === 1 ? "" : "s"} (${keyLabel}).`
          : `Disconnected ${d.disconnected} managed account${d.disconnected === 1 ? "" : "s"} from ${provider}.`,
      );
      opts.onDisconnected?.();
      invalidate();
    },
    onError: (e) => opts.onError(e.message),
  });

  let pending: HermesAccountActions["pending"] = null;
  if (refresh.isPending && refresh.variables) {
    pending = { kind: "refresh", keyLabel: refresh.variables };
  } else if (disconnect.isPending && disconnect.variables) {
    pending = { kind: "disconnect", keyLabel: disconnect.variables };
  }

  return {
    refresh: (keyLabel) => refresh.mutate(keyLabel),
    disconnect: (keyLabel) => disconnect.mutate(keyLabel),
    pending,
  };
}

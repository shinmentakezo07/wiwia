// Cline OAuth hooks — the data half of the shared connect flow
// (pages/oauth-shared.tsx holds the dialogs and badges). Kept hooks-only so
// consumers that just want status queries or the callback banner don't pull
// the component tree in.

import { useEffect, useMemo, useRef, useState } from "react";
import { useMutation, useQueries, useQueryClient } from "@tanstack/react-query";
import { useSearchParams } from "react-router-dom";
import { clineRefresh, clineStatus } from "@/api/client";
import type { ClineStatusResponse } from "@/api/types";

// -- status queries -------------------------------------------------------------

/** Structural view of a react-query status result. Narrower than
 *  `UseQueryResult` on purpose: these components only read these five fields,
 *  and keeping the surface small stops them coupling to react-query generics. */
export type ClineStatusQuery = {
  data: ClineStatusResponse | undefined;
  isPending: boolean;
  isFetching: boolean;
  isError: boolean;
  refetch: () => void;
};

/** Every account's status, fetched under the SAME query key the individual
 *  cards use, so this is one cache entry per provider rather than a parallel
 *  set. Both surfaces (accounts page, provider detail) therefore share status
 *  and invalidate each other correctly. */
export function useClineStatusIndex(names: string[]): {
  byName: Map<string, ClineStatusQuery>;
  connectedNames: string[];
} {
  const results = useQueries({
    queries: names.map((name) => ({
      queryKey: ["cline-oauth-status", name],
      queryFn: () => clineStatus(name),
      refetchInterval: 30_000,
    })),
  });

  return useMemo(() => {
    const byName = new Map<string, ClineStatusQuery>();
    names.forEach((name, i) => {
      const r = results[i];
      if (r) byName.set(name, r as ClineStatusQuery);
    });
    const connectedNames = names.filter((n) => byName.get(n)?.data?.connected === true);
    return { byName, connectedNames };
  }, [names, results]);
}

// -- formatting -----------------------------------------------------------------

function relativeSpan(ms: number): string | null {
  const past = ms < 0;
  const abs = Math.abs(ms);
  const mins = Math.round(abs / 60_000);
  if (mins < 1) return null;
  if (mins < 60) return past ? `${mins}m ago` : `in ${mins}m`;
  const hours = Math.round(mins / 60);
  if (hours < 48) return past ? `${hours}h ago` : `in ${hours}h`;
  return past ? `${Math.round(hours / 24)}d ago` : `in ${Math.round(hours / 24)}d`;
}

/** Absolute timestamp plus how far away it is — "Mar 4, 02:31 PM (in 9d)".
 *  An absolute time alone forces the reader to do the arithmetic against
 *  "now", which is the one thing they are checking this page for. */
export function fmtClineExpiry(iso: string | null | undefined): string {
  if (!iso) return "—";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const abs = d.toLocaleString("en-US", {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
  const rel = relativeSpan(d.getTime() - Date.now());
  return rel ? `${abs} (${rel})` : abs;
}

// -- paste detection ------------------------------------------------------------

export type ClinePasteShape =
  | { kind: "empty" }
  | { kind: "url"; host: string; codeLength: number }
  | { kind: "url-no-code"; host: string }
  | { kind: "blob"; codeLength: number };

/** Describe what the user pasted, without decoding it.
 *
 *  This mirrors the *shape* test in `_extract_code`
 *  (wiwi/providers/cline_oauth.py:51) — a value containing "?" or "#" is treated
 *  as a URL and `code` is read from its query — purely so the UI can tell the
 *  user what will happen. The actual decode stays on the server: it handles
 *  percent-encoded blobs and truncated Google-OAuth codes that a client-side
 *  decoder could not reproduce, so we send the raw string untouched. */
export function describeClinePaste(raw: string): ClinePasteShape {
  const s = raw.trim();
  if (!s) return { kind: "empty" };
  if (s.includes("?") || s.includes("#")) {
    try {
      const u = new URL(s);
      const code = u.searchParams.get("code");
      return code
        ? { kind: "url", host: u.host, codeLength: code.length }
        : { kind: "url-no-code", host: u.host };
    } catch {
      // Has a ? or # but isn't a parseable URL — fall through to "blob".
    }
  }
  return { kind: "blob", codeLength: s.length };
}

// -- token refresh --------------------------------------------------------------

/** Refresh an account's access token on demand. */
export function useClineRefresh(provider: string, onError: (m: string) => void) {
  const qc = useQueryClient();
  const m = useMutation({
    mutationFn: () => clineRefresh(provider),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["cline-oauth-status", provider] });
      void qc.invalidateQueries({ queryKey: ["providers"] });
    },
    onError: (e) => onError(e.message),
  });
  return m;
}

// -- callback banner ------------------------------------------------------------

export type ClineCallbackResult =
  | { ok: true; provider: string; email: string }
  | { ok: false; provider: string; error: string };

/** Reads the redirect params Cline *would* send back to this console, surfaces
 *  them once, and strips them from the URL so a refresh doesn't re-fire.
 *
 *  Dormant today — see oauth-shared's file header. Kept because removing the
 *  only reader would mean that on the day Cline honours `callback_url`, a
 *  successful connect would land the admin on a page showing nothing at all. */
export function useClineCallbackBanner(): {
  result: ClineCallbackResult | null;
  clear: () => void;
} {
  const [searchParams, setSearchParams] = useSearchParams();
  const [result, setResult] = useState<ClineCallbackResult | null>(null);
  const seen = useRef(false);

  useEffect(() => {
    if (seen.current) return;
    const connected = searchParams.get("cline_connected");
    const error = searchParams.get("cline_error");
    if (connected === "1") {
      seen.current = true;
      setResult({
        ok: true,
        provider: searchParams.get("cline_provider") ?? "",
        email: searchParams.get("cline_email") ?? "",
      });
      strip(searchParams, setSearchParams);
    } else if (error) {
      seen.current = true;
      setResult({
        ok: false,
        provider: searchParams.get("cline_provider") ?? "",
        error,
      });
      strip(searchParams, setSearchParams);
    }
  }, [searchParams, setSearchParams]);

  return { result, clear: () => setResult(null) };
}

function strip(
  searchParams: URLSearchParams,
  setSearchParams: (
    next: string | URLSearchParams,
    opts?: { replace?: boolean },
  ) => void,
): void {
  const next = new URLSearchParams(searchParams);
  next.delete("cline_connected");
  next.delete("cline_email");
  next.delete("cline_error");
  next.delete("cline_provider");
  setSearchParams(next.size === 0 ? "" : next, { replace: true });
}

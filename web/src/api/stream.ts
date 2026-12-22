// Single admin SSE connection shared app-wide; pages subscribe per event type.
// The connection lives while the user is authenticated. This module owns the
// context and the subscription hooks only; AdminStreamProvider — the
// component that fills the context — lives in ./stream-provider, so this file
// stays free of component exports (react-refresh).

import { createContext, useContext, useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";

export type Handler = (data: unknown, id: number) => void;

export interface StreamCtx {
  connected: boolean;
  subscribe: (event: string, handler: Handler) => () => void;
}

export const StreamContext = createContext<StreamCtx>({
  connected: false,
  subscribe: () => () => undefined,
});

/** Subscribe to an admin SSE event for the lifetime of the calling component. */
export function useAdminStream(event: string, handler: Handler): boolean {
  const { subscribe, connected } = useContext(StreamContext);
  const ref = useRef(handler);
  ref.current = handler;
  useEffect(() => {
    return subscribe(event, (data, id) => ref.current(data, id));
  }, [event, subscribe]);
  return connected;
}

/**
 * Live-invalidate React Query caches whenever a `log.created` SSE event arrives,
 * so overview/timeseries/logs data refreshes immediately instead of waiting for
 * the next polling interval. Invalidation is throttled to at most once per
 * `minGapMs` to avoid stampeding the server with a burst of refetches when many
 * requests finish in quick succession. Returns the SSE connection state so the
 * caller can render a live badge.
 */
export function useLiveInvalidation(
  queryKeys: string[],
  minGapMs = 1500,
): boolean {
  const qc = useQueryClient();
  const lastRef = useRef(0);
  const connected = useAdminStream("log.created", () => {
    const now = Date.now();
    if (now - lastRef.current < minGapMs) return;
    lastRef.current = now;
    for (const key of queryKeys) {
      qc.invalidateQueries({ queryKey: [key] });
    }
  });
  return connected;
}

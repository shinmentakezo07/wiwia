import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { ReactNode } from "react";
import { WiwiStream } from "./sse";
import { getToken, subscribeToken } from "./client";
import { StreamContext, type Handler } from "./stream";

// Reactive token snapshot: re-reads on any setToken/clearToken (same tab via
// subscribeToken, cross-tab via the storage event bridged inside subscribeToken),
// so the effect below re-runs and the SSE connection always carries the current
// credential — not the one that happened to exist at mount.
function useToken(): string {
  return useSyncExternalStore(subscribeToken, getToken, () => "");
}

export function AdminStreamProvider({ children }: { children: ReactNode }) {
  const [connected, setConnected] = useState(false);
  const handlers = useRef(new Map<string, Set<Handler>>());
  const token = useToken();

  useEffect(() => {
    // Always attempt the connection: a cookie-authenticated admin (username/
    // password login) has no bearer token but the server authorizes
    // /admin/stream from the session cookie. WiwiStream omits the Authorization
    // header when the token is empty and stops (rather than retrying forever)
    // on a 401/403.
    const stream = new WiwiStream("/admin/stream", token, {
      "log.created": (data, id) =>
        handlers.current.get("log.created")?.forEach((h) => h(data, id)),
      "proxy.log": (data, id) =>
        handlers.current.get("proxy.log")?.forEach((h) => h(data, id)),
    });
    stream.onStateChange = setConnected;
    stream.start();
    return () => {
      stream.close();
      setConnected(false);
    };
  }, [token]);

  const subscribe = (event: string, handler: Handler) => {
    let set = handlers.current.get(event);
    if (!set) {
      set = new Set();
      handlers.current.set(event, set);
    }
    set.add(handler);
    return () => {
      set?.delete(handler);
    };
  };

  return <StreamContext.Provider value={{ connected, subscribe }}>{children}</StreamContext.Provider>;
}

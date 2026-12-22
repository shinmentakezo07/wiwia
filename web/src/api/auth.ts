// Auth context: session-cookie auth (username/password) with master-key bearer
// back-compat. The session is a server-held HttpOnly cookie set by /auth/login
// and /auth/signup; /auth/me reports the current user. Master-key admins also
// keep a bearer token in localStorage (loginWithMaster → setToken) so the
// bearer-only /admin/stream SSE and any legacy /admin/* call continue to work.
//
// Playground: the Playground posts to /v1/playground/completions, which
// authenticates with the session cookie and resolves the playground virtual
// key server-side. No key material lives in the browser anymore — the old
// sessionStorage key + 401 re-mint dance is gone (it existed only because the
// per-owner key cap kept expiring the cached bearer out from under the tab).
//
// This module owns the context and the useAuth hook only; AuthProvider — the
// component that fills the context — lives in ./auth-provider, so this file
// stays free of component exports (react-refresh).

import { createContext, useContext } from "react";
import type { User } from "./types";

interface AuthCtx {
  user: User | null;
  loading: boolean;
  signup: (username: string, password: string) => Promise<void>;
  login: (username: string, password: string) => Promise<void>;
  loginWithMaster: (key: string) => Promise<void>;
  logout: () => Promise<void>;
  refresh: () => Promise<void>;
}

export const AuthContext = createContext<AuthCtx>(null!);

export const useAuth = () => useContext(AuthContext);

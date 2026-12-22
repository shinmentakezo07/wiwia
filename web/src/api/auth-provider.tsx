import { useCallback, useEffect, useState } from "react";
import type { ReactNode } from "react";
import {
  clearToken,
  getMe,
  loginUser,
  loginMaster,
  logoutSession,
  setToken,
  signupUser,
} from "./client";
import { AuthContext } from "./auth";
import type { User } from "./types";

export function AuthProvider({ children }: { children: ReactNode }) {
  const [user, setUser] = useState<User | null>(null);
  const [loading, setLoading] = useState(true);

  const refresh = useCallback(async () => {
    try {
      const { user } = await getMe();
      setUser(user);
    } catch {
      setUser(null);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const signup = useCallback(async (u: string, p: string) => {
    const { user } = await signupUser({ username: u, password: p });
    setUser(user);
  }, []);

  const login = useCallback(async (u: string, p: string) => {
    const { user } = await loginUser({ username: u, password: p });
    setUser(user);
  }, []);

  const loginWithMaster = useCallback(async (k: string) => {
    // back-compat: keep the master key for bearer-style calls (/admin/stream
    // SSE, which is bearer-only, and any legacy /admin/* fetch). Validate
    // first — persist only on success, so a rejected key never reaches
    // localStorage or the Settings page.
    const { user } = await loginMaster({ master_key: k });
    setToken(k);
    setUser(user);
  }, []);

  const logout = useCallback(async () => {
    try {
      await logoutSession();
    } catch {
      /* ignore network errors on logout */
    }
    clearToken();
    setUser(null);
  }, []);

  return (
    <AuthContext.Provider value={{ user, loading, signup, login, loginWithMaster, logout, refresh }}>
      {children}
    </AuthContext.Provider>
  );
}

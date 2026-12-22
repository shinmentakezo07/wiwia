import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router-dom";
import { MutationCache, QueryCache, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { ApiError, clearToken } from "@/api/client";
import { AuthProvider } from "@/api/auth-provider";
import { ErrorBoundary } from "@/components/ErrorBoundary";
import { AppRoutes } from "@/App";
import "@/styles.css";

// The console is dark-only (Dra-style design system).
document.documentElement.classList.add("dark");
localStorage.setItem("wiwi.theme", "dark");

// A 401 means the session/key expired — drop stale credentials and bounce to
// /login, otherwise pages would keep rendering their idle empty states for a
// tab that no longer has a valid session (AUDIT #338).
function redirectOnAuthError(e: unknown) {
  if (!(e instanceof ApiError) || e.status !== 401) return;
  clearToken();
  // Never bounce off an auth page: a rejected key on /admin-login (or a
  // stale probe on /signup) must stay put so the form can show the error.
  const path = window.location.pathname.replace(/\/+$/, "");
  const onAuthPage = ["/login", "/signup", "/admin-login"].some((p) => path.endsWith(p));
  if (!onAuthPage) {
    window.location.assign(`${import.meta.env.BASE_URL}login`);
  }
}

const queryClient = new QueryClient({
  defaultOptions: {
    queries: { staleTime: 5_000, retry: 1, refetchOnWindowFocus: false },
  },
  queryCache: new QueryCache({ onError: redirectOnAuthError }),
  mutationCache: new MutationCache({ onError: redirectOnAuthError }),
});

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <AuthProvider>
        <BrowserRouter basename={import.meta.env.BASE_URL}>
          <ErrorBoundary>
            <AppRoutes />
          </ErrorBoundary>
        </BrowserRouter>
      </AuthProvider>
    </QueryClientProvider>
  </StrictMode>,
);

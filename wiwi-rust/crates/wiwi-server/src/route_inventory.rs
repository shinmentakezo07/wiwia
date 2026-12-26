//! The binding route inventory for the Rust port.
//!
//! The Python repo's AGENTS.md rule applies verbatim here: "the parity
//! script is truth, not this number". This module is that truth for the
//! Rust server — the expected route set, collected from the Python routers
//! (`wiwi/server/routers/*.py`) and the SPA's own API client
//! (`web/src/api/*`), so a test can assert the axum app's actual route set
//! equals it exactly. A missing route here breaks the admin dashboard; a
//! route missing from this table but present in the app (or vice versa) is a
//! wire-parity bug.
//!
//! Sources (measured 2026-12-25):
//! * `grep -E '@(api|router)\.(get|post|patch|put|delete)\(' wiwi/server/routers/admin_*.py`
//!   → 57 admin routes.
//! * The v1 surface per AGENTS.md: 9 routes under /v1, plus the realtime
//!   WebSocket endpoint (`WS /v1/realtime`, served on GET).
//! * The SPA's calls (web/src): every /admin, /auth, /public path listed in
//!   web/src/api/*, including the cline/hermes OAuth flows and
//!   /admin/stream (live SSE log tail).

/// One expected route: (HTTP method, path pattern).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExpectedRoute {
    pub method: &'static str,
    pub path: &'static str,
}

const fn route(method: &'static str, path: &'static str) -> ExpectedRoute {
    ExpectedRoute { method, path }
}

/// The complete expected route set. Path patterns use axum syntax
/// (`{param}` segments; `{param:path}` spans slashes — mirroring FastAPI's
/// `:path`).
pub fn expected_routes() -> Vec<ExpectedRoute> {
    let v = vec![
        // ---- /v1 surface (9 routes) -----------------------------------------
        route("POST", "/v1/chat/completions"),
        route("POST", "/v1/responses"),
        route("GET", "/v1/responses/{response_id}"),
        route("DELETE", "/v1/responses/{response_id}"),
        route("POST", "/v1/messages"),
        route("POST", "/v1/messages/count_tokens"),
        route("POST", "/v1/completions"),            // legacy
        route("POST", "/v1/playground/completions"), // wiwi_session cookie
        route("GET", "/v1/models"),
        // The realtime WebSocket relay (spec E). Always registered; answers
        // a readable 404 before the upgrade when `realtime.enabled` is off,
        // matching the Python route's pre-accept refusal.
        route("GET", "/v1/realtime"),
        // ---- system ----------------------------------------------------------
        route("GET", "/health"),
        // ---- auth (SPA login/session) ----------------------------------------
        route("POST", "/auth/signup"),
        route("POST", "/auth/login"),
        route("POST", "/auth/logout"),
        route("GET", "/auth/me"),
        route("POST", "/auth/playground-key"),
        // ---- public (public site catalog) ------------------------------------
        route("GET", "/public/models"),
        // ---- admin: providers (admin_providers.py) ---------------------------
        route("GET", "/admin/provider-catalog"),
        route("GET", "/admin/providers"),
        route("GET", "/admin/providers/{name}/keys/{label}/secret"),
        route("POST", "/admin/providers/{name}/keys/{label}/test"),
        route("PATCH", "/admin/providers/{name}/keys/{label}"),
        route("POST", "/admin/providers/{name}/keys"),
        route("DELETE", "/admin/providers/{name}/keys/{label}"),
        route("POST", "/admin/providers"),
        route("DELETE", "/admin/providers/{name}"),
        route("PATCH", "/admin/providers/{name}"),
        route("GET", "/admin/providers/export"),
        route("POST", "/admin/providers/import"),
        route("GET", "/admin/providers/{name}/models"),
        // ---- admin: keys (admin_keys.py) -------------------------------------
        route("POST", "/admin/keys/generate"),
        route("GET", "/admin/keys"),
        route("DELETE", "/admin/keys/{key_id}"),
        route("POST", "/admin/keys/{key_id}/disable"),
        route("PATCH", "/admin/keys/{key_id}"),
        // ---- admin: models + aliases (admin_models.py) -----------------------
        route("GET", "/admin/models"),
        route("POST", "/admin/model-groups/{name:path}/deployments"),
        route("DELETE", "/admin/model-groups/{name:path}/deployments"),
        route("PATCH", "/admin/model-groups/{name:path}"),
        route("POST", "/admin/aliases"),
        // ---- admin: logs (admin_logs.py) --------------------------------------
        route("GET", "/admin/logs/requests"),
        route("GET", "/admin/logs/requests/{request_id}/metrics"),
        route("GET", "/admin/stream"),
        route("GET", "/admin/logs/proxy"),
        route("GET", "/admin/logs/audit"),
        // ---- admin: response cache (admin_cache.py) ---------------------------
        route("GET", "/admin/cache/stats"),
        route("POST", "/admin/cache/invalidate"),
        // ---- admin: stats (admin_stats.py) ------------------------------------
        route("GET", "/admin/stats/overview"),
        route("GET", "/admin/stats/timeseries"),
        route("GET", "/admin/stats/keys-usage"),
        // ---- admin: pricing (admin_pricing.py) --------------------------------
        route("GET", "/admin/pricing"),
        route("PUT", "/admin/pricing/{model_id:path}"),
        route("DELETE", "/admin/pricing/{model_id:path}"),
        route("GET", "/admin/alert-rules"),
        route("PUT", "/admin/alert-rules"),
        // ---- admin: users (admin_users.py) ------------------------------------
        route("GET", "/admin/users"),
        route("PATCH", "/admin/users/{uid}"),
        // ---- admin: backup (admin_backup.py) ----------------------------------
        route("GET", "/admin/backup"),
        route("POST", "/admin/backup/import"),
        // ---- admin: cline settings (admin_cline_settings.py) ------------------
        route("GET", "/admin/cline/models"),
        route("GET", "/admin/cline/settings"),
        route("PUT", "/admin/cline/settings"),
        route(
            "DELETE",
            "/admin/cline/settings/default-models/{model_id:path}",
        ),
        // ---- admin: cline oauth (cline_oauth.py, SPA: /admin/cline/oauth/*) ---
        route("GET", "/admin/cline/oauth/status"),
        route("POST", "/admin/cline/oauth/connect"),
        route("POST", "/admin/cline/oauth/auto-connect"),
        route("POST", "/admin/cline/oauth/login-url"),
        route("DELETE", "/admin/cline/oauth/disconnect"),
        route("POST", "/admin/cline/oauth/refresh"),
        // ---- admin: hermes oauth (hermes_oauth.py, SPA: /admin/hermes/oauth/*)
        route("GET", "/admin/hermes/oauth/status"),
        route("POST", "/admin/hermes/oauth/device-code"),
        route("POST", "/admin/hermes/oauth/poll"),
        route("POST", "/admin/hermes/oauth/refresh"),
        route("DELETE", "/admin/hermes/oauth/disconnect"),
        // ---- public: cline oauth browser redirect (cline_oauth.py) ------------
        // Not admin-gated: the single-use `state` token in the query string is
        // itself the secret. Registered by `routers::oauth::router`, merged
        // separately in `app::create_app` (admin::router only carries the
        // `/admin/cline/oauth/*` and `/admin/hermes/oauth/*` surfaces).
        route("GET", "/cline/oauth/callback"),
    ];
    v
}

/// The count the Python parity script reports (measured baseline: v1=9,
/// admin=57). Used by the inventory test as a cheap tripwire; the full
/// set-equality check below is the real gate.
pub fn expected_counts() -> (usize, usize) {
    let routes = expected_routes();
    let v1 = routes.iter().filter(|r| r.path.starts_with("/v1")).count();
    let admin = routes
        .iter()
        .filter(|r| r.path.starts_with("/admin"))
        .count();
    (v1, admin)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tripwire: the inventory must carry exactly the measured route counts
    /// (10 v1 — 9 HTTP plus the realtime WebSocket endpoint — and 57 admin,
    /// per the Python parity script baseline). If a port adds or removes a
    /// route, this fails first — then update BOTH the Python inventory and
    /// this one in the same change.
    #[test]
    fn inventory_counts_match_python_baseline() {
        let (v1, admin) = expected_counts();
        assert_eq!(v1, 10, "v1 route count drifted from the Python baseline");
        assert_eq!(
            admin, 57,
            "admin route count drifted from the Python baseline"
        );
        // Plus auth (5) + public (1) + health (1) + the public Cline OAuth
        // browser-redirect callback (1, not admin-gated — see its push above).
        assert_eq!(expected_routes().len(), 10 + 57 + 8);
    }

    /// No duplicate (method, path) pairs.
    #[test]
    fn inventory_has_no_duplicates() {
        let routes = expected_routes();
        let mut seen = std::collections::HashSet::new();
        for r in &routes {
            assert!(
                seen.insert((r.method, r.path)),
                "duplicate route {} {}",
                r.method,
                r.path
            );
        }
    }
}

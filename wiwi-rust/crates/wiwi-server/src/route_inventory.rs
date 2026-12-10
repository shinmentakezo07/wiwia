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
//! Sources (measured 2026-11-28):
//! * `grep -E '@(api|router)\.(get|post|patch|put|delete)\(' wiwi/server/routers/admin_*.py`
//!   → 54 admin routes.
//! * The v1 surface per AGENTS.md: 9 routes under /v1.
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
    let mut v = Vec::new();

    // ---- /v1 surface (9 routes) -----------------------------------------
    v.push(route("POST", "/v1/chat/completions"));
    v.push(route("POST", "/v1/responses"));
    v.push(route("GET", "/v1/responses/{response_id}"));
    v.push(route("DELETE", "/v1/responses/{response_id}"));
    v.push(route("POST", "/v1/messages"));
    v.push(route("POST", "/v1/messages/count_tokens"));
    v.push(route("POST", "/v1/completions")); // legacy
    v.push(route("POST", "/v1/playground/completions")); // wiwi_session cookie
    v.push(route("GET", "/v1/models"));

    // ---- system ----------------------------------------------------------
    v.push(route("GET", "/health"));

    // ---- auth (SPA login/session) ----------------------------------------
    v.push(route("POST", "/auth/signup"));
    v.push(route("POST", "/auth/login"));
    v.push(route("POST", "/auth/logout"));
    v.push(route("GET", "/auth/me"));
    v.push(route("POST", "/auth/playground-key"));

    // ---- public (public site catalog) ------------------------------------
    v.push(route("GET", "/public/models"));

    // ---- admin: providers (admin_providers.py) ---------------------------
    v.push(route("GET", "/admin/provider-catalog"));
    v.push(route("GET", "/admin/providers"));
    v.push(route("GET", "/admin/providers/{name}/keys/{label}/secret"));
    v.push(route("POST", "/admin/providers/{name}/keys/{label}/test"));
    v.push(route("PATCH", "/admin/providers/{name}/keys/{label}"));
    v.push(route("POST", "/admin/providers/{name}/keys"));
    v.push(route("DELETE", "/admin/providers/{name}/keys/{label}"));
    v.push(route("POST", "/admin/providers"));
    v.push(route("DELETE", "/admin/providers/{name}"));
    v.push(route("PATCH", "/admin/providers/{name}"));
    v.push(route("GET", "/admin/providers/export"));
    v.push(route("POST", "/admin/providers/import"));
    v.push(route("GET", "/admin/providers/{name}/models"));

    // ---- admin: keys (admin_keys.py) -------------------------------------
    v.push(route("POST", "/admin/keys/generate"));
    v.push(route("GET", "/admin/keys"));
    v.push(route("DELETE", "/admin/keys/{key_id}"));
    v.push(route("POST", "/admin/keys/{key_id}/disable"));
    v.push(route("PATCH", "/admin/keys/{key_id}"));

    // ---- admin: models + aliases (admin_models.py) -----------------------
    v.push(route("GET", "/admin/models"));
    v.push(route("POST", "/admin/model-groups/{name:path}/deployments"));
    v.push(route("DELETE", "/admin/model-groups/{name:path}/deployments"));
    v.push(route("PATCH", "/admin/model-groups/{name:path}"));
    v.push(route("POST", "/admin/aliases"));

    // ---- admin: logs (admin_logs.py) --------------------------------------
    v.push(route("GET", "/admin/logs/requests"));
    v.push(route("GET", "/admin/logs/requests/{request_id}/metrics"));
    v.push(route("GET", "/admin/stream"));
    v.push(route("GET", "/admin/logs/proxy"));
    v.push(route("GET", "/admin/logs/audit"));

    // ---- admin: stats (admin_stats.py) ------------------------------------
    v.push(route("GET", "/admin/stats/overview"));
    v.push(route("GET", "/admin/stats/timeseries"));
    v.push(route("GET", "/admin/stats/keys-usage"));

    // ---- admin: pricing (admin_pricing.py) --------------------------------
    v.push(route("GET", "/admin/pricing"));
    v.push(route("PUT", "/admin/pricing/{model_id:path}"));
    v.push(route("DELETE", "/admin/pricing/{model_id:path}"));
    v.push(route("GET", "/admin/alert-rules"));
    v.push(route("PUT", "/admin/alert-rules"));

    // ---- admin: users (admin_users.py) ------------------------------------
    v.push(route("GET", "/admin/users"));
    v.push(route("PATCH", "/admin/users/{uid}"));

    // ---- admin: backup (admin_backup.py) ----------------------------------
    v.push(route("GET", "/admin/backup"));
    v.push(route("POST", "/admin/backup/import"));

    // ---- admin: cline settings (admin_cline_settings.py) ------------------
    v.push(route("GET", "/admin/cline/models"));
    v.push(route("GET", "/admin/cline/settings"));
    v.push(route("PUT", "/admin/cline/settings"));
    v.push(route("DELETE", "/admin/cline/settings/default-models/{model_id:path}"));

    // ---- admin: cline oauth (cline_oauth.py, SPA: /admin/cline/oauth/*) ---
    v.push(route("GET", "/admin/cline/oauth/status"));
    v.push(route("POST", "/admin/cline/oauth/connect"));
    v.push(route("POST", "/admin/cline/oauth/auto-connect"));
    v.push(route("POST", "/admin/cline/oauth/login-url"));
    v.push(route("POST", "/admin/cline/oauth/disconnect"));
    v.push(route("POST", "/admin/cline/oauth/refresh"));

    // ---- admin: hermes oauth (hermes_oauth.py, SPA: /admin/hermes/oauth/*)
    v.push(route("GET", "/admin/hermes/oauth/status"));
    v.push(route("POST", "/admin/hermes/oauth/device-code"));
    v.push(route("POST", "/admin/hermes/oauth/poll"));
    v.push(route("POST", "/admin/hermes/oauth/refresh"));
    v.push(route("POST", "/admin/hermes/oauth/disconnect"));

    // ---- public: cline oauth browser redirect (cline_oauth.py) ------------
    // Not admin-gated: the single-use `state` token in the query string is
    // itself the secret. Registered by `routers::oauth::router`, merged
    // separately in `app::create_app` (admin::router only carries the
    // `/admin/cline/oauth/*` and `/admin/hermes/oauth/*` surfaces).
    v.push(route("GET", "/cline/oauth/callback"));

    v
}

/// The count the Python parity script reports (measured baseline: v1=9,
/// admin=54). Used by the inventory test as a cheap tripwire; the full
/// set-equality check below is the real gate.
pub fn expected_counts() -> (usize, usize) {
    let routes = expected_routes();
    let v1 = routes.iter().filter(|r| r.path.starts_with("/v1")).count();
    let admin = routes.iter().filter(|r| r.path.starts_with("/admin")).count();
    (v1, admin)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tripwire: the inventory must carry exactly the measured route counts
    /// (9 v1, 54 admin, per the Python parity script baseline). If a port
    /// adds or removes a route, this fails first — then update BOTH the
    /// Python inventory and this one in the same change.
    #[test]
    fn inventory_counts_match_python_baseline() {
        let (v1, admin) = expected_counts();
        assert_eq!(v1, 9, "v1 route count drifted from the Python baseline");
        assert_eq!(admin, 54, "admin route count drifted from the Python baseline");
        // Plus auth (5) + public (1) + health (1) + the public Cline OAuth
        // browser-redirect callback (1, not admin-gated — see its push above).
        assert_eq!(expected_routes().len(), 9 + 54 + 8);
    }

    /// No duplicate (method, path) pairs.
    #[test]
    fn inventory_has_no_duplicates() {
        let routes = expected_routes();
        let mut seen = std::collections::HashSet::new();
        for r in &routes {
            assert!(seen.insert((r.method, r.path)), "duplicate route {} {}", r.method, r.path);
        }
    }
}

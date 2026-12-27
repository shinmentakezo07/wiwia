//! Port of the SPA static mount at the bottom of `create_app`
//! (wiwi/server/app.py ~line 3519): `SPAStaticFiles` — StaticFiles with SPA
//! history fallback so client-side routes like /login or /app survive hard
//! refresh, serving the built admin UI (wiwi/server/static, produced by
//! `cd web && npm run build`).
//!
//! Binding semantics (mirrored exactly):
//! * The HTML entry document is served `no-cache`: hashed assets under
//!   /assets/ may be cached forever, but a heuristically cached index pins
//!   the previous build's hashed filenames after a redeploy.
//! * Missing assets never use the history fallback: returning index.html
//!   for a removed JavaScript chunk produces a misleading import error.
//!   `assets/*` paths that miss return 404 "Static asset not found" with
//!   `Cache-Control: no-store`.
//! * Any other unknown path falls through to index.html (`no-cache`) so
//!   the SPA's client-side router takes over.
//! * The mount is at "/" AFTER all API routes, so /admin/*, /v1/*, /auth/*,
//!   /public/* and /health still return JSON.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tower_http::services::ServeDir;

/// Resolve the static dir the way the Python app does: `WIWI_STATIC_DIR`
/// env override, else the crate-level static dir. In the built binary the
/// default points at the packaged copy of `wiwi/server/static`; in dev it
/// points at the checkout's `wiwi/server/static`.
pub fn resolve_static_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("WIWI_STATIC_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    let p = PathBuf::from("wiwi/server/static");
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

/// The SPA static service: serves the built dashboard with the
/// history-fallback rules. Mount it as the app's fallback (after all API
/// routes), the way Python mounts SPAStaticFiles at "/".
pub struct SpaStatic {
    dir: PathBuf,
    serve: ServeDir,
    metrics_path: String,
}

impl SpaStatic {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir: PathBuf = dir.into();
        let serve = ServeDir::new(dir.clone());
        SpaStatic {
            dir,
            serve,
            metrics_path: "/metrics".to_string(),
        }
    }

    pub fn with_metrics_path(mut self, path: String) -> Self {
        self.metrics_path = path;
        self
    }

    pub async fn serve(&self, req: Request) -> Response {
        let path = req.uri().path().to_string();
        // Normalize the leading "/" the way StaticFiles sees the mount-relative path.
        let rel = path.trim_start_matches('/');

        // 1. A real file that exists: serve it, with `no-cache` on HTML
        //    entry documents (see module docs).
        let file_path = self.sanitize(rel);
        if let Some(fp) = file_path {
            if fp.is_file() {
                let is_html = rel.is_empty() || rel == "index.html" || rel.ends_with(".html");
                let mut resp = self.serve_file(req).await;
                if is_html {
                    resp.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                }
                return resp;
            }
        }

        // 2. Missing assets never use the history fallback (a removed JS
        //    chunk served as index.html produces a misleading import error).
        if rel == "assets" || rel.starts_with("assets/") {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
                .header(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"))
                .body(Body::from("Static asset not found"))
                .unwrap();
        }

        // 2.5 Port of `_api_404`: API prefixes that fell through every router
        // (or fell through with a non-matching method) must return a JSON 404,
        // never the SPA's `index.html` with a 200 (AUDIT #349).
        let trimmed = path.trim_end_matches('/');
        let norm = if trimmed.is_empty() { "/" } else { trimmed };
        if !(norm == "/admin/ui" || norm.starts_with("/admin/ui/")) {
            let is_v1 = norm == "/v1" || norm.starts_with("/v1/");
            let mp_raw = self.metrics_path.trim_end_matches('/');
            let mp = if mp_raw.is_empty() {
                "/__none__"
            } else {
                mp_raw
            };
            let extra = ["/admin", "/auth", "/public", mp];
            let in_api = is_v1
                || norm == "/health"
                || norm.starts_with("/health/")
                || extra
                    .iter()
                    .any(|p| norm == *p || norm.starts_with(&format!("{}/", p)));
            if in_api {
                let rid = req
                    .headers()
                    .get("x-wiwi-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let payload = if is_v1 {
                    if norm.starts_with("/v1/messages") {
                        serde_json::Value::Object(wiwi_wire::anthropic_messages::error_body(
                            404,
                            "not_found_error",
                            "Not Found",
                            rid,
                        ))
                    } else if norm.starts_with("/v1/responses") {
                        serde_json::Value::Object(wiwi_wire::openai_responses::error_body(
                            404,
                            "not_found_error",
                            "Not Found",
                        ))
                    } else {
                        serde_json::Value::Object(wiwi_wire::openai_chat::error_body(
                            404,
                            "not_found_error",
                            "Not Found",
                        ))
                    }
                } else {
                    serde_json::json!({"detail": "Not Found"})
                };
                let mut builder = Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
                    .header(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                if !rid.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(rid) {
                        builder = builder.header("x-wiwi-request-id", hv);
                    }
                }
                return builder
                    .body(Body::from(payload.to_string()))
                    .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response());
            }
        }

        // 3. SPA history fallback: index.html, no-cache.
        let index = self.dir.join("index.html");
        match tokio::fs::read(&index).await {
            Ok(bytes) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
                .header(header::CONTENT_TYPE, HeaderValue::from_static("text/html"))
                .body(Body::from(bytes))
                .unwrap(),
            Err(_) => (
                StatusCode::NOT_FOUND,
                "admin UI static assets not built (run: cd web && npm run build)",
            )
                .into_response(),
        }
    }

    /// Reject traversal outside the static dir.
    fn sanitize(&self, rel: &str) -> Option<PathBuf> {
        let decoded = percent_encoding::percent_decode_str(rel)
            .decode_utf8()
            .ok()?;
        let candidate = self.dir.join(Path::new(decoded.as_ref()));
        let canonical_dir = self.dir.canonicalize().ok()?;
        let parent = candidate.parent()?.canonicalize().ok()?;
        if parent.starts_with(&canonical_dir) {
            Some(candidate)
        } else {
            None
        }
    }

    async fn serve_file(&self, req: Request) -> Response {
        // Delegate to ServeDir for correct content types, ETags, etc.
        use tower::ServiceExt;
        match self.serve.clone().oneshot(req).await {
            Ok(resp) => resp.map(Body::new),
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "static error").into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &std::path::Path, rel: &str, content: &[u8]) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[tokio::test]
    async fn serves_files_html_nocache_and_history_fallback() {
        let tmp = tempdir_for_test();
        write(&tmp, "index.html", b"<html>spa</html>");
        write(&tmp, "assets/app-abc123.js", b"console.log(1)");
        let spa = SpaStatic::new(&tmp);

        // HTML entry: no-cache.
        let req = Request::builder()
            .uri("/index.html")
            .body(Body::empty())
            .unwrap();
        let resp = spa.serve(req).await;
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        // Hashed asset: served.
        let req = Request::builder()
            .uri("/assets/app-abc123.js")
            .body(Body::empty())
            .unwrap();
        let resp = spa.serve(req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Client-side route: history fallback to index.html, no-cache.
        let req = Request::builder()
            .uri("/login")
            .body(Body::empty())
            .unwrap();
        let resp = spa.serve(req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        // Missing asset: hard 404, no-store — NEVER index.html.
        let req = Request::builder()
            .uri("/assets/removed-chunk.js")
            .body(Body::empty())
            .unwrap();
        let resp = spa.serve(req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
    }

    fn tempdir_for_test() -> std::path::PathBuf {
        static CTR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = CTR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wiwi-spa-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn api_prefixes_return_json_404_not_spa_html() {
        let dir = tempdir_for_test();
        write(&dir, "index.html", b"<html>spa</html>");
        let metrics_path = "/custom-metrics".to_string();
        let spa = SpaStatic::new(&dir).with_metrics_path(metrics_path);

        for (method, path) in [
            ("GET", "/v1/nonexistent"),
            ("POST", "/admin/nonexistent"),
            ("GET", "/auth/nope"),
            ("GET", "/health/nope"),
            ("GET", "/custom-metrics/sub"),
            ("GET", "/admin/model-groups"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            let resp = spa.serve(req).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/json"),
                "{method} {path}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
            let _ = body;
        }

        // Real group-like SPA client routes still fall back to index.html.
        let req = Request::builder()
            .uri("/dashboard/models")
            .body(Body::empty())
            .unwrap();
        let resp = spa.serve(req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        std::fs::remove_dir_all(&dir).ok();
    }
}

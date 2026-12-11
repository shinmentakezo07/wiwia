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
}

impl SpaStatic {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir: PathBuf = dir.into();
        let serve = ServeDir::new(dir.clone());
        SpaStatic { dir, serve }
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
        let dir = std::env::temp_dir().join(format!("wiwi-spa-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

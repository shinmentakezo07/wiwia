//! Port of `wiwi/providers/opencode_version.py` — the cached OpenCode (Zen)
//! CLI version used for the `User-Agent: opencode/<version>` header.

use parking_lot::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const NPM_LATEST_URL: &str = "https://registry.npmjs.org/opencode-ai/latest";
pub const TTL_S: f64 = 300.0;
pub const TICK_S: f64 = 300.0;
pub const FIRST_SWEEP_DELAY_S: f64 = 10.0;
pub const FETCH_TIMEOUT_S: f64 = 10.0;
/// Sent when no fetch has succeeded yet. It must be a version the upstream
/// still ACCEPTS — the free tier's gate reads the User-Agent, and
/// `opencode/unknown` answers 403 FreeTierError while this answers 200.
pub const FALLBACK_VERSION: &str = "1.19.0";
const MAX_HEADER_LEN: usize = 256;

#[derive(Debug, Default)]
struct Cache {
    version: Option<String>,
    fetched_at: Option<Instant>,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// Return the last known OpenCode version without doing I/O.
pub fn get_cached_version() -> String {
    cache()
        .lock()
        .version
        .clone()
        .unwrap_or_else(|| FALLBACK_VERSION.to_string())
}

/// True when the cached version has reached the five-minute TTL.
pub fn is_stale(_now: Option<f64>) -> bool {
    let cache = cache().lock();
    match cache.fetched_at {
        Some(t) => t.elapsed().as_secs_f64() >= TTL_S,
        None => true,
    }
}

/// Read the registry's `version` field, sanitized for a header value.
fn parse_version(value: Option<&serde_json::Value>) -> Option<String> {
    let text: String = value?
        .as_str()?
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .collect();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(MAX_HEADER_LEN).collect())
    }
}

async fn fetch_npm_version(client: &reqwest::Client) -> Option<String> {
    let resp = client
        .get(NPM_LATEST_URL)
        .header("Accept", "application/json")
        .header("User-Agent", "wiwi-opencode-version-refresh")
        .timeout(Duration::from_secs_f64(FETCH_TIMEOUT_S))
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let data: serde_json::Value = resp.json().await.ok()?;
    parse_version(data.get("version"))
}

/// Fetch the latest release from npm and update the cache. Returns the new
/// version on success, None on failure (cache kept).
pub async fn refresh_version() -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(FETCH_TIMEOUT_S))
        .build()
        .ok()?;
    let version = fetch_npm_version(&client).await?;
    let mut c = cache().lock();
    c.version = Some(version.clone());
    c.fetched_at = Some(Instant::now());
    Some(version)
}

/// The `User-Agent` value the adapter sends.
pub fn build_user_agent() -> String {
    format!("opencode/{}", get_cached_version())
}

/// Test seam: seed/reset the module cache without network.
pub fn set_cached_for_tests(version: Option<&str>, fetched_at: Option<Instant>) {
    let mut c = cache().lock();
    c.version = version.map(String::from);
    c.fetched_at = fetched_at;
}

/// Background task refreshing the cached version every 5 min.
pub struct OpencodeVersionRefresh {
    stop: std::sync::Arc<tokio::sync::Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Default for OpencodeVersionRefresh {
    fn default() -> Self {
        Self::new()
    }
}

impl OpencodeVersionRefresh {
    pub fn new() -> Self {
        OpencodeVersionRefresh {
            stop: std::sync::Arc::new(tokio::sync::Notify::new()),
            task: None,
        }
    }

    pub fn start(&mut self) {
        if self.task.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let stop = self.stop.clone();
        self.task = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(FIRST_SWEEP_DELAY_S)).await;
            loop {
                let _ = refresh_version().await;
                let sleep = tokio::time::sleep(Duration::from_secs_f64(TICK_S));
                tokio::select! {
                    _ = sleep => {}
                    _ = stop.notified() => return,
                }
            }
        }));
    }

    pub async fn stop(&mut self) {
        self.stop.notify_waiters();
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests share one process-wide cache; keep them from interleaving.
    static CACHE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn fallback_is_a_version_the_gate_accepts() {
        let _guard = CACHE_LOCK.lock();
        set_cached_for_tests(None, None);
        assert_eq!(get_cached_version(), "1.19.0");
        assert_eq!(build_user_agent(), "opencode/1.19.0");
        assert!(is_stale(None));
    }

    #[test]
    fn seeded_version_is_used() {
        let _guard = CACHE_LOCK.lock();
        set_cached_for_tests(Some("1.42.0"), Some(Instant::now()));
        assert_eq!(build_user_agent(), "opencode/1.42.0");
        assert!(!is_stale(None));
        set_cached_for_tests(None, None);
    }

    #[test]
    fn versions_are_sanitized_for_the_header() {
        assert_eq!(
            parse_version(Some(&serde_json::json!(" 1.2.3 "))),
            Some("1.2.3".into())
        );
        assert_eq!(
            parse_version(Some(&serde_json::json!("1.2\r\n3"))),
            Some("1.23".into())
        );
        assert_eq!(parse_version(Some(&serde_json::json!(7))), None);
        assert_eq!(parse_version(Some(&serde_json::json!("   "))), None);
        assert_eq!(parse_version(None), None);
    }
}

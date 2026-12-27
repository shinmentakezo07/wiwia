//! Port of `wiwi/providers/opencode_version.py` — the cached OpenCode (Zen)
//! CLI version used for the `User-Agent: opencode/<version>` header.

use parking_lot::Mutex;
use std::sync::{LazyLock, OnceLock};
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
    /// Monotonic seconds (mirrors Python's `_fetched_at: float = 0.0`).
    fetched_at: f64,
}

fn monotonic_s() -> f64 {
    static BOOT: LazyLock<Instant> = LazyLock::new(Instant::now);
    BOOT.elapsed().as_secs_f64()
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
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| FALLBACK_VERSION.to_string())
}

/// True when the cached version has reached the five-minute TTL.
/// Mirrors Python `(now_or_monotonic() - _fetched_at) >= TTL_S` with
/// `_fetched_at` defaulting to `0.0`.
pub fn is_stale(now: Option<f64>) -> bool {
    let now = now.unwrap_or_else(monotonic_s);
    (now - cache().lock().fetched_at) >= TTL_S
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
    c.fetched_at = monotonic_s();
    Some(version)
}

/// The `User-Agent` value the adapter sends.
pub fn build_user_agent() -> String {
    format!("opencode/{}", get_cached_version())
}

/// Test seam: seed/reset the module cache without network.
pub fn set_cached_for_tests(version: Option<&str>, fetched_at: Option<f64>) {
    let mut c = cache().lock();
    c.version = version.map(String::from);
    c.fetched_at = fetched_at.unwrap_or(0.0);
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
        // `notify_one` stores a permit if the loop is mid-fetch rather than
        // awaiting `notified()` right now (Python's Event stays set).
        self.stop.notify_one();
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
        // Python `_fetched_at = 0.0`: staleness compares against the supplied
        // monotonic timestamp (`time.monotonic()` on real calls).
        assert!(is_stale(Some(TTL_S)));
    }

    #[test]
    fn seeded_version_is_used() {
        let _guard = CACHE_LOCK.lock();
        set_cached_for_tests(Some("1.42.0"), Some(monotonic_s()));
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

    #[test]
    fn is_stale_uses_supplied_monotonic_now_and_default_zero_fetch() {
        let _guard = CACHE_LOCK.lock();
        // Python `_fetched_at` starts at 0.0: at now=100 age is 100 (<300 TTL),
        // at now=300 it reaches TTL.
        set_cached_for_tests(None, None);
        assert!(!is_stale(Some(100.0)));
        assert!(is_stale(Some(300.0)));
        set_cached_for_tests(Some("1.40.0"), Some(1_000.0));
        assert!(!is_stale(Some(1_299.9)));
        assert!(is_stale(Some(1_300.0)));
        // Empty cached string falls back (`_cached_version or FALLBACK_VERSION`).
        set_cached_for_tests(Some(""), Some(1_000.0));
        assert_eq!(get_cached_version(), FALLBACK_VERSION);
        set_cached_for_tests(None, None);
    }

    #[tokio::test]
    async fn version_worker_start_stop_are_idempotent() {
        let mut w = OpencodeVersionRefresh::new();
        w.start();
        w.start();
        // Still inside FIRST_SWEEP_DELAY_S: stop must cancel promptly without network.
        w.stop().await;
        assert!(w.task.is_none());
        w.start();
        w.stop().await;
    }
}

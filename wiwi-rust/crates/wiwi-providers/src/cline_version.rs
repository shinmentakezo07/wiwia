//! Port of `wiwi/providers/cline_version.py` — the cached Cline CLI and core
//! versions used to build Cline's client-identification headers.
//!
//! The Python refreshes this cache from the npm registry in a background
//! task; the synchronous header path only reads the cache, so a slow or
//! failing registry never blocks a gateway request.

use parking_lot::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const NPM_CLI_LATEST_URL: &str = "https://registry.npmjs.org/cline/latest";
pub const NPM_CORE_LATEST_URL: &str = "https://registry.npmjs.org/@cline/core/latest";
pub const TTL_S: f64 = 300.0;
pub const TICK_S: f64 = 300.0;
pub const FIRST_SWEEP_DELAY_S: f64 = 10.0;
pub const FETCH_TIMEOUT_S: f64 = 10.0;
pub const FALLBACK_VERSION: &str = "unknown";

#[derive(Debug, Default, Clone)]
struct Cache {
    cli: Option<String>,
    core: Option<String>,
    fetched_at: Option<Instant>,
    /// Per-value fallback timestamp, mirroring the Python's two separate
    /// `_cli_fetched_at` / `_core_fetched_at` counters (both start at 0).
    cli_fetched: Option<Instant>,
    core_fetched: Option<Instant>,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// Return the last known Cline CLI version without doing I/O.
pub fn get_cached_cli_version() -> String {
    cache()
        .lock()
        .cli
        .clone()
        .unwrap_or_else(|| FALLBACK_VERSION.to_string())
}

/// Return the last known Cline core version without doing I/O.
pub fn get_cached_core_version() -> String {
    cache()
        .lock()
        .core
        .clone()
        .unwrap_or_else(|| FALLBACK_VERSION.to_string())
}

/// True when either cached value has reached the five-minute TTL.
///
/// The Python compares `min(_cli_fetched_at, _core_fetched_at)`, and both
/// start at 0 — so an unset side makes the pair stale immediately.
pub fn is_stale(now: Option<f64>) -> bool {
    let cache = cache().lock();
    let now = now.unwrap_or_else(boot_elapsed_s);
    let age = |t: Option<Instant>| -> f64 {
        match t {
            Some(t) => t.elapsed().as_secs_f64(),
            // A never-fetched side: as stale as it gets.
            None => f64::INFINITY,
        }
    };
    // min(fetched_at) == the older fetch == the LARGER age.
    let fetched_age = age(cache.cli_fetched).max(age(cache.core_fetched));
    let fetched_at = now - fetched_age.min(now);
    (now - fetched_at) >= TTL_S
}

fn boot_elapsed_s() -> f64 {
    static BOOT: OnceLock<Instant> = OnceLock::new();
    BOOT.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Test seam: seed or reset both module caches without network.
pub fn set_cached_for_tests(cli: Option<&str>, core: Option<&str>, fetched_at: Option<Instant>) {
    let mut c = cache().lock();
    c.cli = cli.map(String::from);
    c.core = core.map(String::from);
    c.fetched_at = fetched_at;
    c.cli_fetched = fetched_at;
    c.core_fetched = fetched_at;
}

fn parse_version(value: Option<&serde_json::Value>) -> Option<String> {
    let s = value?.as_str()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

async fn fetch_npm_version(client: &reqwest::Client, url: &str, _kind: &str) -> Option<String> {
    let resp = client
        .get(url)
        .header("Accept", "application/json")
        .header("User-Agent", "wiwi-cline-version-refresh")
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

/// Fetch both npm versions and update each cache independently. A failed
/// fetch leaves its previous entry untouched; this never raises.
pub async fn refresh_version() -> (Option<String>, Option<String>) {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(FETCH_TIMEOUT_S))
        .build()
    else {
        return (None, None);
    };
    let cli = fetch_npm_version(&client, NPM_CLI_LATEST_URL, "cli").await;
    let core = fetch_npm_version(&client, NPM_CORE_LATEST_URL, "core").await;
    let now = Instant::now();
    {
        let mut c = cache().lock();
        if let Some(v) = cli.clone() {
            c.cli = Some(v);
            c.cli_fetched = Some(now);
        }
        if let Some(v) = core.clone() {
            c.core = Some(v);
            c.core_fetched = Some(now);
        }
        c.fetched_at = Some(now);
    }
    (cli, core)
}

/// Return the cached Cline CLI version for synchronous header building.
pub fn client_version() -> String {
    get_cached_cli_version()
}

/// Return the cached Cline core version for synchronous header building.
pub fn core_version() -> String {
    get_cached_core_version()
}

/// Port of `ClineVersionRefresh` — a background task refreshing both values.
pub struct ClineVersionRefresh {
    stop: std::sync::Arc<tokio::sync::Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Default for ClineVersionRefresh {
    fn default() -> Self {
        Self::new()
    }
}

impl ClineVersionRefresh {
    pub fn new() -> Self {
        ClineVersionRefresh {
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

    /// Every test seeds and resets the one process-wide cache, so they must
    /// not interleave: run under a single lock (AUDIT-style shared-state race).
    static CACHE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn cached_values_default_to_unknown() {
        let _guard = CACHE_LOCK.lock();
        set_cached_for_tests(None, None, None);
        assert_eq!(get_cached_cli_version(), "unknown");
        assert_eq!(get_cached_core_version(), "unknown");
    }

    #[test]
    fn seeded_values_are_returned() {
        let _guard = CACHE_LOCK.lock();
        set_cached_for_tests(Some("1.2.3"), Some("4.5.6"), Some(Instant::now()));
        assert_eq!(client_version(), "1.2.3");
        assert_eq!(core_version(), "4.5.6");
        assert!(!is_stale(Some(1.0)));
        // Reset so other tests see the empty cache.
        set_cached_for_tests(None, None, None);
    }

    #[test]
    fn unset_cache_is_stale() {
        let _guard = CACHE_LOCK.lock();
        set_cached_for_tests(None, None, None);
        assert!(is_stale(Some(1000.0)));
    }
}

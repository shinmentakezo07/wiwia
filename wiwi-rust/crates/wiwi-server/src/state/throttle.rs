//! Auth-adjacent throttling state: login/signup attempt throttling and the
//! Postgres bearer-token cache.

use super::*;

/// Port of `_AttemptThrottle` — failure-only throttle for login/signup.
pub struct AttemptThrottle {
    limit: i64,
    window_s: f64,
    max_keys: usize,
    origin: Instant,
    hits: parking_lot::Mutex<HashMap<String, Vec<f64>>>,
}

impl AttemptThrottle {
    pub fn new(limit: i64, window_s: f64) -> Self {
        AttemptThrottle {
            limit,
            window_s,
            max_keys: 10_000,
            origin: Instant::now(),
            hits: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    fn now(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    fn drop_stale(&self, hits: &mut HashMap<String, Vec<f64>>, now: f64) {
        let cutoff = now - self.window_s;
        hits.retain(|_, v| !v.is_empty() && v[v.len() - 1] > cutoff);
        if hits.len() > self.max_keys {
            let mut entries: Vec<(String, f64)> = hits
                .iter()
                .map(|(k, v)| (k.clone(), v.last().copied().unwrap_or(0.0)))
                .collect();
            entries.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            let n = (self.max_keys / 10).max(1);
            for (k, _) in entries.into_iter().take(n) {
                hits.remove(&k);
            }
        }
    }

    pub fn check(&self, scope: &str) -> (bool, i64) {
        let now = self.now();
        let cutoff = now - self.window_s;
        let mut hits = self.hits.lock();
        let evs: Vec<f64> = hits
            .get(scope)
            .map(|v| v.iter().copied().filter(|t| *t > cutoff).collect())
            .unwrap_or_default();
        if evs.len() as i64 >= self.limit {
            let retry = (self.window_s - (now - evs[0])).max(1.0) as i64 + 1;
            hits.insert(scope.to_string(), evs);
            return (false, retry);
        }
        if !evs.is_empty() {
            hits.insert(scope.to_string(), evs);
        }
        if hits.len() > self.max_keys {
            self.drop_stale(&mut hits, now);
        }
        (true, 0)
    }

    pub fn record_failure(&self, scope: &str) {
        let now = self.now();
        let cutoff = now - self.window_s;
        let mut hits = self.hits.lock();
        let mut evs: Vec<f64> = hits
            .get(scope)
            .map(|v| v.iter().copied().filter(|t| *t > cutoff).collect())
            .unwrap_or_default();
        evs.push(now);
        hits.insert(scope.to_string(), evs);
        if hits.len() > self.max_keys {
            self.drop_stale(&mut hits, now);
        }
    }

    /// Port of `try_consume` — reserve an attempt slot atomically (check and
    /// record under one lock), returning `(allowed, retry_after_seconds)`.
    pub fn try_consume(&self, scope: &str) -> (bool, i64) {
        let now = self.now();
        let cutoff = now - self.window_s;
        let mut hits = self.hits.lock();
        let mut evs: Vec<f64> = hits
            .get(scope)
            .map(|v| v.iter().copied().filter(|t| *t > cutoff).collect())
            .unwrap_or_default();
        if evs.len() as i64 >= self.limit {
            let retry = (self.window_s - (now - evs[0])).max(1.0) as i64 + 1;
            hits.insert(scope.to_string(), evs);
            return (false, retry);
        }
        evs.push(now);
        hits.insert(scope.to_string(), evs);
        if hits.len() > self.max_keys {
            self.drop_stale(&mut hits, now);
        }
        (true, 0)
    }

    pub fn reset(&self, scope: &str) {
        self.hits.lock().remove(scope);
    }

    pub fn len(&self) -> usize {
        self.hits.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Port of `_PgBearerCache` — 256-entry, use-ordered LRU of plaintext
/// playground keys.
pub struct PgBearerCache {
    max: usize,
    items: parking_lot::Mutex<indexmap::IndexMap<String, String>>,
}

impl Default for PgBearerCache {
    fn default() -> Self {
        Self::new(256)
    }
}

impl PgBearerCache {
    pub fn new(max: usize) -> Self {
        PgBearerCache {
            max,
            items: parking_lot::Mutex::new(indexmap::IndexMap::new()),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let mut items = self.items.lock();
        let val = items.shift_remove(key)?;
        let out = val.clone();
        items.insert(key.to_string(), val);
        Some(out)
    }

    pub fn set(&self, key: &str, plaintext: String) {
        let mut items = self.items.lock();
        items.shift_remove(key);
        items.insert(key.to_string(), plaintext);
        while items.len() > self.max {
            let oldest = items.keys().next().cloned();
            if let Some(k) = oldest {
                items.shift_remove(&k);
            } else {
                break;
            }
        }
    }

    pub fn remove(&self, key: &str) {
        self.items.lock().shift_remove(key);
    }

    pub fn drop_key(&self, key: &str) {
        self.remove(key);
    }

    pub fn len(&self) -> usize {
        self.items.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.lock().is_empty()
    }
}

//! Port of `wiwi/ratelimit/redis.py` -- Redis-backed rate limiter for
//! multi-worker deployments, using sorted sets for sliding-window counting.
//!
//! Same `check` / `record_tokens` / `release` surface as the in-memory
//! [`RateLimiter`](crate::RateLimiter). When Redis is configured but
//! unreachable, every call falls back to the in-memory implementation so
//! the gateway always works in dev (Python's degraded mode).
//!
//! Token accounting: each sorted-set member is `"{ts}:{cost}:{uid}"` -- the
//! score carries the timestamp for window pruning, and the member carries
//! the token cost so TPM windows enforce a token *sum* (not a request count)
//! plus a unique uid so concurrent same-second, same-cost reservations
//! cannot collide (`ZADD` overwrites same-member entries, silently dropping
//! a reservation). The uid is the request id when one is given, which is
//! what lets `record_tokens` reconcile the estimate down to actual usage.

use std::time::{Duration, Instant};

use redis::aio::{ConnectionManager, ConnectionManagerConfig};

use crate::clock;
use crate::RateLimiter;

/// Sliding window length (seconds), shared with the memory backend.
const WINDOW_S: f64 = 60.0;
/// Bound the first-connect attempt so a configured-but-down Redis degrades to
/// the local windows promptly instead of holding every request behind the
/// connection manager's default retry schedule.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);
/// After a connect failure, skip Redis attempts for this long.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(2);

/// Sorted-set member: `{ts}:{cost}:{uid}`.
fn member(ts: f64, cost: i64, uid: &str) -> String {
    format!("{ts}:{cost}:{uid}")
}

/// Hash key mapping `uid -> member` for still-estimated reservations. The
/// sorted set alone cannot tell a reservation from confirmed usage, so a
/// release would otherwise delete tokens the provider really billed. It is
/// written by `check` and removed by `record_tokens`; `release` only
/// touches members still present in it.
fn reserved_key(scope: &str) -> String {
    format!("{scope}:reserved")
}

/// Port of `RedisRateLimiter`.
pub struct RedisRateLimiter {
    local: RateLimiter,
    client: Option<redis::Client>,
    /// Lazily-connected manager (auto-reconnects, cheap to clone).
    conn: tokio::sync::RwLock<Option<ConnectionManager>>,
    /// Serializes connection attempts only; normal requests clone the
    /// manager under a read lock and never wait for a connect.
    connect_lock: tokio::sync::Mutex<()>,
    /// Time of the last failed connect attempt, for a short circuit-breaker
    /// that keeps the degraded path fast when Redis is down.
    last_failure: std::sync::Mutex<Option<Instant>>,
    /// Set by `close()`: subsequent calls serve from local windows, as Python's
    /// calls do once `self._redis.aclose()` makes every Redis command raise.
    closed: std::sync::atomic::AtomicBool,
}

impl RedisRateLimiter {
    pub fn new(redis_url: &str, global_rpm: Option<i64>, global_tpm: Option<i64>) -> Self {
        let client = match redis::Client::open(redis_url) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "redis rate limiter: unusable connection info; using per-process windows"
                );
                None
            }
        };
        RedisRateLimiter {
            local: RateLimiter::new(global_rpm, global_tpm),
            client,
            conn: tokio::sync::RwLock::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            last_failure: std::sync::Mutex::new(None),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Close the Redis connection (port of `RedisRateLimiter.close`).
    /// Like Python after `aclose()`, later calls fall back to local windows.
    pub async fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        *self.conn.write().await = None;
    }

    fn in_failure_cooldown(&self) -> bool {
        self.last_failure
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .is_some_and(|at| at.elapsed() < FAILURE_COOLDOWN)
    }

    fn mark_failure(&self) {
        if let Ok(mut guard) = self.last_failure.lock() {
            *guard = Some(Instant::now());
        }
    }

    fn clear_failure(&self) {
        if let Ok(mut guard) = self.last_failure.lock() {
            *guard = None;
        }
    }

    /// The shared connection, or `None` when Redis is unusable (the caller
    /// then takes the local path).
    async fn connection(&self) -> Option<ConnectionManager> {
        if self.closed.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let client = self.client.as_ref()?;
        if let Some(c) = self.conn.read().await.clone() {
            return Some(c);
        }
        if self.in_failure_cooldown() {
            return None;
        }
        let _connecting = self.connect_lock.lock().await;
        if let Some(c) = self.conn.read().await.clone() {
            return Some(c);
        }
        if self.in_failure_cooldown() {
            return None;
        }
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(CONNECT_TIMEOUT)
            .set_response_timeout(RESPONSE_TIMEOUT)
            .set_number_of_retries(1)
            .set_factor(50)
            .set_max_delay(100);
        match client.get_connection_manager_with_config(config).await {
            Ok(c) => {
                self.clear_failure();
                *self.conn.write().await = Some(c.clone());
                Some(c)
            }
            Err(e) => {
                self.mark_failure();
                tracing::debug!(
                    error = %e,
                    "redis rate limiter unreachable; using per-process windows"
                );
                None
            }
        }
    }

    /// Returns `(allowed, retry_after_seconds)`.
    ///
    /// Reserves in every window FIRST and undoes the reservation on refusal
    /// (Python's order): two concurrent callers racing the same last slot
    /// both see the same live totals, so exactly one is admitted.
    pub async fn check(
        &self,
        key_id: &str,
        key_rpm: Option<i64>,
        key_tpm: Option<i64>,
        est_tokens: i64,
        request_id: &str,
    ) -> (bool, i64) {
        let Some(mut conn) = self.connection().await else {
            return self
                .local
                .check(key_id, key_rpm, key_tpm, est_tokens, request_id);
        };
        let now = clock::wall();
        // (scope, limit, is_token)
        let mut scopes: Vec<(String, i64, bool)> = Vec::new();
        // Global scopes keep the truthy test: 0 has always meant "cap off".
        if let Some(rpm) = self.local.global_rpm.filter(|v| *v != 0) {
            scopes.push(("global:rpm".to_string(), rpm, false));
        }
        if let Some(tpm) = self.local.global_tpm.filter(|v| *v != 0) {
            scopes.push(("global:tpm".to_string(), tpm, true));
        }
        // Key-scoped limits are tested with `is not None`, not truthiness:
        // a stored `rpm: 0` must fail closed (AUDIT #163).
        if let Some(rpm) = key_rpm {
            scopes.push((format!("{key_id}:rpm"), rpm, false));
        }
        if let Some(tpm) = key_tpm {
            scopes.push((format!("{key_id}:tpm"), tpm, true));
        }
        if scopes.is_empty() {
            return (true, 0);
        }
        // One uid per check(), not one per scope (round 194): minting a
        // fresh id inside the loop stored four different identities in the
        // four windows, so release()/record_tokens() -- which match by
        // request id -- could never find anything, and reservations leaked
        // until the 60s prune.
        let uid = if request_id.is_empty() {
            uuid::Uuid::new_v4().simple().to_string()
        } else {
            request_id.to_string()
        };
        // Python `redis.py` embeds raw `est_tokens` (`cost = est_tokens if
        // is_token else 1`) in the member string, unclamped.
        let members: Vec<String> = scopes
            .iter()
            .map(|(_, _, is_token)| member(now, if *is_token { est_tokens } else { 1 }, &uid))
            .collect();
        let mut pipe = redis::pipe();
        pipe.atomic();
        for (scope, _, _) in &scopes {
            pipe.cmd("ZREMRANGEBYSCORE")
                .arg(scope)
                .arg(0.0)
                .arg(now - WINDOW_S)
                .ignore();
        }
        for ((scope, _, _), m) in scopes.iter().zip(&members) {
            pipe.cmd("ZADD").arg(scope).arg(now).arg(m).ignore();
            pipe.cmd("HSET")
                .arg(reserved_key(scope))
                .arg(&uid)
                .arg(m)
                .ignore();
        }
        // Tokens-per-minute is a token budget, not a request budget: sum the
        // per-member token costs (the cost lives in the member string; a
        // score read would only give timestamps). One fetch serves both the
        // sum and the oldest-timestamp read.
        for (scope, _, _) in &scopes {
            pipe.cmd("ZRANGE").arg(scope).arg(0).arg(-1);
        }
        let raw: Vec<redis::Value> = match pipe.query_async(&mut conn).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "redis rate limit check failed; using local windows");
                return self
                    .local
                    .check(key_id, key_rpm, key_tpm, est_tokens, request_id);
            }
        };
        for (i, (scope, limit, _)) in scopes.iter().enumerate() {
            if *limit <= 0 {
                Self::undo(&mut conn, &scopes, &members, &uid).await;
                return (false, WINDOW_S as i64);
            }
            let Some(live) = raw
                .get(i)
                .and_then(|v| redis::from_redis_value::<Vec<String>>(v).ok())
            else {
                // Python falls into `except Exception` and serves from memory
                // (leaving any reserved members for the 60 s window prune).
                return self
                    .local
                    .check(key_id, key_rpm, key_tpm, est_tokens, request_id);
            };
            let mut total: i64 = 0;
            for m in &live {
                let Some(cost) = m
                    .split(':')
                    .nth(1)
                    .and_then(|c| c.trim().parse::<i64>().ok())
                else {
                    // `int(m.split(":")[1])` raising ValueError in Python is a
                    // Redis-path failure -> per-call memory fallback, no undo.
                    return self
                        .local
                        .check(key_id, key_rpm, key_tpm, est_tokens, request_id);
                };
                total += cost;
            }
            if total > *limit {
                // Undo the reservation and report when the window frees up.
                Self::undo(&mut conn, &scopes, &members, &uid).await;
                let retry_after = Self::oldest_retry_after(&mut conn, scope, now).await;
                return (false, retry_after.min(WINDOW_S as i64));
            }
        }
        (true, 0)
    }

    /// Remove one check's reservations from every scope (best-effort).
    async fn undo(
        conn: &mut ConnectionManager,
        scopes: &[(String, i64, bool)],
        members: &[String],
        uid: &str,
    ) {
        let mut pipe = redis::pipe();
        pipe.atomic();
        for ((scope, _, _), m) in scopes.iter().zip(members) {
            pipe.cmd("ZREM").arg(scope).arg(m).ignore();
            pipe.cmd("HDEL").arg(reserved_key(scope)).arg(uid).ignore();
        }
        let _ = pipe.query_async::<Vec<redis::Value>>(conn).await;
    }

    /// `Retry-After` from the oldest live member in `scope`; the arithmetic
    /// lives in the shared `compute_retry_after_seconds`. A failed read
    /// conservatively returns the full window so the client backs off.
    async fn oldest_retry_after(conn: &mut ConnectionManager, scope: &str, now: f64) -> i64 {
        let oldest: Option<Vec<(String, f64)>> = redis::cmd("ZRANGE")
            .arg(scope)
            .arg(0)
            .arg(0)
            .arg("WITHSCORES")
            .query_async(conn)
            .await
            .ok();
        crate::compute_retry_after_seconds(oldest.and_then(|v| v.first().map(|(_, s)| *s)), now)
    }

    /// Refund an admission reservation that never consumed tokens. Only
    /// members still present in the per-scope reservation hash are removed,
    /// so confirmed usage written by `record_tokens` is never deleted. An
    /// id-less call cannot be matched in Redis (each reservation got a
    /// random uid); it falls through to the in-memory backend, whose
    /// id-less fallback is documented for callers that predate request ids.
    pub async fn release(&self, key_id: &str, request_id: &str) {
        if !request_id.is_empty() {
            if let Some(mut conn) = self.connection().await {
                let scopes: Vec<String> = if key_id.is_empty() {
                    vec!["global:tpm".to_string(), "global:rpm".to_string()]
                } else {
                    vec![
                        format!("{key_id}:tpm"),
                        format!("{key_id}:rpm"),
                        "global:tpm".to_string(),
                        "global:rpm".to_string(),
                    ]
                };
                let mut pipe = redis::pipe();
                pipe.atomic();
                let mut any = false;
                for scope in &scopes {
                    let m: Option<String> = redis::cmd("HGET")
                        .arg(reserved_key(scope))
                        .arg(request_id)
                        .query_async(&mut conn)
                        .await
                        .ok()
                        .flatten();
                    if let Some(m) = m {
                        any = true;
                        pipe.cmd("ZREM").arg(scope).arg(&m).ignore();
                        pipe.cmd("HDEL")
                            .arg(reserved_key(scope))
                            .arg(request_id)
                            .ignore();
                    }
                }
                if any {
                    let _ = pipe.query_async::<Vec<redis::Value>>(&mut conn).await;
                }
            }
        }
        self.local.release(key_id, request_id);
    }

    /// Post-request confirmation of actual token usage. Reconciles the
    /// Redis reservation tagged with `request_id` down to the actual usage
    /// so the next admission check sums real consumption, not just
    /// estimates.
    pub async fn record_tokens(&self, key_id: &str, tokens: i64, request_id: &str) {
        if !request_id.is_empty() {
            if let Some(mut conn) = self.connection().await {
                let actual = tokens.max(0);
                for scope in [format!("{key_id}:tpm"), "global:tpm".to_string()] {
                    let members: Vec<String> = match redis::cmd("ZRANGE")
                        .arg(&scope)
                        .arg(0)
                        .arg(-1)
                        .query_async(&mut conn)
                        .await
                    {
                        Ok(v) => v,
                        // Python's outer `except Exception: pass` aborts the
                        // scope loop on a Redis error.
                        Err(_) => break,
                    };
                    // Python matches `m.split(":")[2] == request_id` (third
                    // colon-delimited field, not the tail after two colons).
                    let Some(target) = members
                        .into_iter()
                        .find(|m| m.split(':').nth(2) == Some(request_id))
                    else {
                        continue;
                    };
                    let parts: Vec<&str> = target.splitn(3, ':').collect();
                    if parts.len() < 3 {
                        break;
                    }
                    // `float(ts)` raising ValueError in Python also aborts the
                    // loop into `except Exception: pass`.
                    let Ok(ts) = parts[0].parse::<f64>() else {
                        break;
                    };
                    let uid = parts[2];
                    // The replacement member differs from the original
                    // whenever est != actual, so a plain ZADD would leave the
                    // estimate in place alongside the reconciled member
                    // (double-counting). Remove the old one first; keeping
                    // the uid makes a second record_tokens call for the same
                    // request idempotent.
                    let mut pipe = redis::pipe();
                    pipe.atomic();
                    pipe.cmd("ZREM").arg(&scope).arg(&target).ignore();
                    pipe.cmd("ZADD")
                        .arg(&scope)
                        .arg(ts)
                        .arg(member(ts, actual, uid))
                        .ignore();
                    // Confirmed usage is no longer refundable.
                    pipe.cmd("HDEL").arg(reserved_key(&scope)).arg(uid).ignore();
                    let _ = pipe.query_async::<Vec<redis::Value>>(&mut conn).await;
                }
            }
        }
        self.local.record_tokens(key_id, tokens, request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_carries_ts_cost_and_uid() {
        let m = member(123.5, 42, "req1");
        let parts: Vec<&str> = m.splitn(3, ':').collect();
        assert_eq!(parts[0], "123.5");
        assert_eq!(parts[1], "42");
        assert_eq!(parts[2], "req1");
    }

    #[test]
    fn reserved_key_is_namespaced_per_scope() {
        assert_eq!(reserved_key("global:tpm"), "global:tpm:reserved");
    }

    /// A backend with no usable client (bad URL / Redis down at boot) must
    /// degrade to the in-memory windows instead of refusing traffic.
    #[test]
    fn a_disabled_backend_serves_from_memory() {
        let l = RedisRateLimiter {
            local: RateLimiter::new(None, None),
            client: None,
            conn: tokio::sync::RwLock::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            last_failure: std::sync::Mutex::new(None),
            closed: std::sync::atomic::AtomicBool::new(false),
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                assert_eq!(l.check("k", Some(2), None, 0, "r1").await, (true, 0));
                assert_eq!(l.check("k", Some(2), None, 0, "r2").await, (true, 0));
                assert!(!l.check("k", Some(2), None, 0, "r3").await.0);
                l.record_tokens("k", 10, "r1").await;
                l.release("k", "r2").await;
                // r3 was refused (its reservation undone), r2 refunded.
                assert_eq!(l.local.scope_total("k:rpm"), 1);
            });
    }

    /// The failure cooldown short-circuits connection attempts, so a downed
    /// Redis does not stall the first request of every tick.
    #[test]
    fn failure_cooldown_skips_connect_attempts() {
        let l = RedisRateLimiter::new("redis://127.0.0.1:1/", None, None);
        *l.last_failure.lock().unwrap() = Some(Instant::now());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                assert!(l.connection().await.is_none());
            });
    }

    #[tokio::test]
    async fn outage_fallback_is_per_call_into_one_persistent_local_limiter() {
        // Port 1 refuses connections immediately; Python keeps falling back
        // per call into the same `self._memory` instance (not a fresh one).
        let l = RedisRateLimiter::new("redis://127.0.0.1:1/0", Some(2), None);
        assert_eq!(l.check("k", Some(2), None, 0, "r1").await, (true, 0));
        assert_eq!(l.check("k", Some(2), None, 0, "r2").await, (true, 0));
        assert!(!l.check("k", Some(2), None, 0, "r3").await.0);
        // A refused check reserved nothing locally.
        l.release("k", "r3").await;
        assert!(!l.check("k", Some(2), None, 0, "r4").await.0);
        // Releasing a live reservation frees the local slot.
        l.release("k", "r1").await;
        assert_eq!(l.check("k", Some(2), None, 0, "r5").await, (true, 0));
    }

    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Mutex;

    /// Minimal in-process RESP2 sorted-set + hash server so the Redis code
    /// path (MULTI/EXEC, pipelines, ZRANGE WITHSCORES, undo, reconcile) is
    /// exercised over real TCP without a system `redis-server` binary.
    #[derive(Default)]
    struct MockRedis {
        zsets: HashMap<String, Vec<(String, f64)>>,
        hashes: HashMap<String, HashMap<String, String>>,
    }

    fn bulk(s: &str) -> Vec<u8> {
        format!("${}\r\n{s}\r\n", s.len()).into_bytes()
    }

    fn resp_array(parts: Vec<Vec<u8>>) -> Vec<u8> {
        let mut out = format!("*{}\r\n", parts.len()).into_bytes();
        for p in parts {
            out.extend_from_slice(&p);
        }
        out
    }

    fn sort_z(z: &mut [(String, f64)]) {
        z.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
    }

    impl MockRedis {
        fn exec_single(&mut self, args: &[String]) -> Vec<u8> {
            let cmd = args[0].to_ascii_uppercase();
            match cmd.as_str() {
                "ZREMRANGEBYSCORE" => {
                    let lo: f64 = args[2].parse().unwrap();
                    let hi: f64 = args[3].parse().unwrap();
                    let z = self.zsets.entry(args[1].clone()).or_default();
                    let before = z.len();
                    z.retain(|(_, s)| !(*s >= lo && *s <= hi));
                    format!(":{}\r\n", before - z.len()).into_bytes()
                }
                "ZADD" => {
                    let score: f64 = args[2].parse().unwrap();
                    let m = args[3].clone();
                    let z = self.zsets.entry(args[1].clone()).or_default();
                    let existed = z.iter().any(|(mem, _)| mem == &m);
                    z.retain(|(mem, _)| mem != &m);
                    z.push((m, score));
                    sort_z(z);
                    if existed {
                        b":0\r\n".to_vec()
                    } else {
                        b":1\r\n".to_vec()
                    }
                }
                "ZREM" => {
                    let z = self.zsets.entry(args[1].clone()).or_default();
                    let before = z.len();
                    z.retain(|(mem, _)| mem != &args[2]);
                    format!(":{}\r\n", before - z.len()).into_bytes()
                }
                "ZRANGE" => {
                    let z = self.zsets.entry(args[1].clone()).or_default();
                    sort_z(z);
                    let len = z.len() as i64;
                    let start = if args[2].parse::<i64>().unwrap() < 0 {
                        (len + args[2].parse::<i64>().unwrap()).max(0)
                    } else {
                        args[2].parse::<i64>().unwrap()
                    };
                    let raw_stop: i64 = args[3].parse().unwrap();
                    let stop = if raw_stop < 0 {
                        len + raw_stop
                    } else {
                        raw_stop
                    };
                    let withscores = args.len() > 4 && args[4].eq_ignore_ascii_case("WITHSCORES");
                    let mut parts = Vec::new();
                    if start < len && stop >= start {
                        for (m, s) in &z[start as usize..=(stop.min(len - 1)) as usize] {
                            parts.push(bulk(m));
                            if withscores {
                                parts.push(bulk(&format!("{s}")));
                            }
                        }
                    }
                    resp_array(parts)
                }
                "HSET" => {
                    let h = self.hashes.entry(args[1].clone()).or_default();
                    let new = h.insert(args[2].clone(), args[3].clone()).is_none();
                    if new {
                        b":1\r\n".to_vec()
                    } else {
                        b":0\r\n".to_vec()
                    }
                }
                "HDEL" => {
                    let h = self.hashes.entry(args[1].clone()).or_default();
                    let n = if h.remove(&args[2]).is_some() { 1 } else { 0 };
                    format!(":{n}\r\n").into_bytes()
                }
                "HGET" => match self.hashes.get(&args[1]).and_then(|h| h.get(&args[2])) {
                    Some(v) => bulk(v),
                    None => b"$-1\r\n".to_vec(),
                },
                _ => b"+OK\r\n".to_vec(),
            }
        }
    }

    async fn read_line(r: &mut BufReader<OwnedReadHalf>) -> Option<String> {
        let mut line = String::new();
        if r.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        Some(line.trim_end_matches(['\r', '\n']).to_string())
    }

    async fn read_command(r: &mut BufReader<OwnedReadHalf>) -> Option<Vec<String>> {
        let hdr = read_line(r).await?;
        let n: usize = hdr.strip_prefix('*')?.parse().ok()?;
        let mut args = Vec::with_capacity(n);
        for _ in 0..n {
            let len_hdr = read_line(r).await?;
            let len: usize = len_hdr.strip_prefix('$')?.parse().ok()?;
            let mut buf = vec![0u8; len + 2];
            r.read_exact(&mut buf).await.ok()?;
            args.push(String::from_utf8_lossy(&buf[..len]).into_owned());
        }
        Some(args)
    }

    async fn serve_conn(stream: TcpStream, state: Arc<Mutex<MockRedis>>) {
        let (read_half, mut write_half): (OwnedReadHalf, OwnedWriteHalf) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut in_multi = false;
        let mut queued: Vec<Vec<String>> = Vec::new();
        while let Some(args) = read_command(&mut reader).await {
            let cmd = args[0].to_ascii_uppercase();
            let out = match cmd.as_str() {
                "MULTI" => {
                    in_multi = true;
                    queued.clear();
                    b"+OK\r\n".to_vec()
                }
                "EXEC" => {
                    let q = std::mem::take(&mut queued);
                    in_multi = false;
                    let mut s = state.lock().await;
                    resp_array(q.iter().map(|c| s.exec_single(c)).collect())
                }
                "DISCARD" => {
                    in_multi = false;
                    queued.clear();
                    b"+OK\r\n".to_vec()
                }
                _ if in_multi => {
                    queued.push(args);
                    b"+QUEUED\r\n".to_vec()
                }
                _ => state.lock().await.exec_single(&args),
            };
            if write_half.write_all(&out).await.is_err() {
                break;
            }
        }
    }

    async fn start_mock_redis() -> (String, Arc<Mutex<MockRedis>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockRedis::default()));
        let server_state = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = Arc::clone(&server_state);
                tokio::spawn(serve_conn(stream, s));
            }
        });
        (format!("redis://{addr}/0"), state, handle)
    }

    #[tokio::test]
    async fn live_redis_token_sum_undo_reconcile_and_release_parity() {
        let (url, state, server) = start_mock_redis().await;
        let l = RedisRateLimiter::new(&url, None, None);

        assert_eq!(l.check("k", Some(5), Some(100), 80, "r1").await, (true, 0));
        {
            let s = state.lock().await;
            assert_eq!(s.zsets["k:rpm"].len(), 1);
            assert_eq!(s.zsets["k:tpm"].len(), 1);
            assert_eq!(s.hashes["k:tpm:reserved"].len(), 1);
        }

        // 80 + 50 > 100: refused and ALL scopes' reservations undone.
        let (ok, retry) = l.check("k", Some(5), Some(100), 50, "r2").await;
        assert!(!ok);
        assert!((1..=60).contains(&retry), "{retry}");
        {
            let s = state.lock().await;
            assert_eq!(s.zsets["k:rpm"].len(), 1, "undone RPM reservation leaked");
            assert_eq!(s.zsets["k:tpm"].len(), 1, "undone TPM reservation leaked");
            assert_eq!(s.hashes["k:tpm:reserved"].len(), 1);
            assert!(!s.hashes["k:tpm:reserved"].contains_key("r2"));
        }
        // Redis path served admission, so the local fallback windows stayed empty.
        assert_eq!(l.local.window_count(), 0);

        // Reconcile estimate 80 -> actual 20: old member removed, hash entry HDEL'd.
        l.record_tokens("k", 20, "r1").await;
        {
            let s = state.lock().await;
            assert_eq!(
                s.zsets["k:tpm"].len(),
                1,
                "estimate duplicated on reconcile"
            );
            assert!(s.zsets["k:tpm"][0].0.ends_with(":20:r1"));
            assert!(!s.hashes["k:tpm:reserved"].contains_key("r1"));
        }

        // release() after record_tokens must not delete confirmed TPM, but does
        // remove r1's still-estimated RPM slot from its reserved hash.
        l.release("k", "r1").await;
        {
            let s = state.lock().await;
            assert_eq!(s.zsets["k:tpm"].len(), 1, "confirmed usage was refunded");
            assert_eq!(s.zsets["k:rpm"].len(), 0);
        }

        // Exact boundary after reconcile: 20 + 80 == 100 fits (would fail with 180).
        assert_eq!(l.check("k", Some(5), Some(100), 80, "r4").await, (true, 0));

        // close() stops Redis use; subsequent checks serve local windows.
        // Redis `k:tpm` holds 100 (20 + 80), so a further 80 would be refused
        // there; local memory never mirrored r1/r4 admissions into an absent
        // window (`record_tokens` skips missing windows, memory.py:211-212).
        assert_eq!(l.local.scope_total("k:tpm"), 0);
        l.close().await;
        assert_eq!(
            l.check("k", None, Some(100), 80, "after-close").await,
            (true, 0)
        );
        assert_eq!(l.local.scope_total("k:tpm"), 80);

        server.abort();
    }

    #[tokio::test]
    async fn malformed_redis_member_cost_falls_back_to_memory_without_undo() {
        let (url, state, server) = start_mock_redis().await;
        // Python `int(m.split(":")[1])` raises on a member without a cost
        // field -> `except Exception` -> `self._memory.check(...)` (no undo).
        state
            .lock()
            .await
            .zsets
            .entry("k:tpm".to_string())
            .or_default()
            .push(("garbage".to_string(), clock::wall() - 1.0));

        let l = RedisRateLimiter::new(&url, None, None);
        assert_eq!(l.check("k", None, Some(100), 10, "fb").await, (true, 0));
        assert_eq!(l.local.scope_total("k:tpm"), 10);
        assert_eq!(state.lock().await.zsets["k:tpm"].len(), 2);

        server.abort();
    }

    #[tokio::test]
    async fn redis_record_tokens_matches_python_third_colon_field() {
        // Python `m.split(":")[2] == request_id`: a colon inside the uid
        // means the full request_id never matches, whereas the third field
        // alone matches that segment (redis.py:303-304).
        let (url, state, server) = start_mock_redis().await;
        let l = RedisRateLimiter::new(&url, None, None);
        assert!(l.check("k", None, Some(100), 80, "a:b").await.0);

        l.record_tokens("k", 20, "a:b").await;
        assert_eq!(
            state.lock().await.zsets["k:tpm"].len(),
            1,
            "full uid with colon must not match in Python"
        );
        assert!(state.lock().await.zsets["k:tpm"][0].0.contains(":80:"));

        // Segment match: request_id "a" matches `m.split(":")[2]` and replaces it.
        l.record_tokens("k", 20, "a").await;
        {
            let s = state.lock().await;
            assert_eq!(s.zsets["k:tpm"].len(), 1);
            assert!(s.zsets["k:tpm"][0].0.ends_with(":20:a:b"));
        }

        server.abort();
    }
}

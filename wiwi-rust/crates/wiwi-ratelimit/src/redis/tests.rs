use super::*;

#[test]
fn redis_retry_after_matches_python_truncation() {
    // Remaining < 1 s truncates to 0 then adds 1 (not the memory
    // backend's max(1.0)-before-cast schedule).
    assert_eq!(compute_retry_after_seconds(Some(100.5), 160.0), 1);
    assert_eq!(compute_retry_after_seconds(Some(100.0), 160.0), 1);
    assert_eq!(compute_retry_after_seconds(Some(100.0), 130.0), 31);
    assert_eq!(compute_retry_after_seconds(Some(100.0), 200.0), 1);
    assert_eq!(compute_retry_after_seconds(None, 160.0), 60);
}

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

#[tokio::test]
async fn failed_connect_has_no_cooldown_before_recovery() {
    // Python has no `_disabled_until` circuit breaker: every call after a
    // failed Redis connect retries Redis and falls back per call. Recover
    // on the SAME address immediately (well inside the old 2s cooldown).
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let l = RedisRateLimiter::new(&format!("redis://{addr}/0"), Some(2), None);
    assert!(l.connection().await.is_none());

    let listener = TcpListener::bind(addr).await.unwrap();
    let state = Arc::new(Mutex::new(MockRedis::default()));
    let server_state = Arc::clone(&state);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = Arc::clone(&server_state);
            tokio::spawn(serve_conn(stream, s));
        }
    });
    assert_eq!(l.check("k", Some(2), None, 0, "r1").await, (true, 0));
    assert_eq!(
        l.local.window_count(),
        0,
        "recovered call must reach Redis immediately, not 2s-cooldown memory"
    );
    assert_eq!(state.lock().await.zsets["k:rpm"].len(), 1);
    server.abort();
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

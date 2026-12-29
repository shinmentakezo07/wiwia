//! Port of `wiwi/cache/singleflight.py` — concurrent-request dedupe
//! (singleflight) for non-streaming completions.
//!
//! Two identical deterministic requests arriving together would otherwise
//! make two upstream calls. The first caller becomes the *leader* and runs
//! the work; the others wait on its result and are served from it, exactly as
//! if the response cache had hit. The key is `response_cache_key` (which
//! includes `key_id`), so requests from different virtual keys never share a
//! result.
//!
//! Streaming is deliberately excluded: fanning one upstream stream out to N
//! encoders with independent request ids and cancellation semantics is a much
//! larger change than this module is worth.
//!
//! Cancellation: a waiter hanging up does not cancel the leader (its
//! receiver is simply dropped). If the *leader* is cancelled (its future is
//! dropped), the flight is removed and its senders drop unsent, so waiters
//! retry as the new leader. That keeps the rare path correct without
//! detaching the upstream call from a request context that owns billing and
//! logging.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use tokio::sync::oneshot;
use wiwi_ir::types::{AssistantTurn, Usage};

/// What a leader hands to its waiters.
///
/// `payload` is the encoded response body, produced with the leader's
/// request id; waiters rebase it onto their own id. `turn` is kept so the
/// leader can continue through pricing/cache-store with the decoded result.
#[derive(Clone, Debug, Default)]
pub struct FlightResult {
    pub payload: serde_json::Value,
    pub usage: Option<Usage>,
    pub cost: f64,
    pub turn: Option<AssistantTurn>,
}

struct Flight<E> {
    waiters: usize,
    senders: Vec<oneshot::Sender<Result<FlightResult, E>>>,
}

pub struct SingleFlight<E> {
    max_flights: usize,
    max_waiters: usize,
    flights: Mutex<HashMap<String, Flight<E>>>,
    pub leaders: AtomicU64,
    /// Completed successful joins: bumped only when a waiter receives the
    /// leader's result (never on leader error/death or waiter drop).
    pub joined: AtomicU64,
    pub bypassed: AtomicU64,
}

impl<E> SingleFlight<E> {
    pub fn new(max_flights: usize, max_waiters: usize) -> Self {
        SingleFlight {
            max_flights: max_flights.max(1),
            max_waiters,
            flights: Mutex::new(HashMap::new()),
            leaders: AtomicU64::new(0),
            joined: AtomicU64::new(0),
            bypassed: AtomicU64::new(0),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(2048, 64)
    }
}

enum Slot<E> {
    Wait(oneshot::Receiver<Result<FlightResult, E>>),
    Bypass,
    NoFlight,
}

impl<E: Clone> SingleFlight<E> {
    /// Return `(result, joined)`; `joined` means another caller led.
    pub async fn run<F, Fut>(&self, key: &str, mut factory: F) -> Result<(FlightResult, bool), E>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<FlightResult, E>>,
    {
        for _attempt in 0..2 {
            // ---- waiter path
            let slot = {
                let mut flights = self.flights.lock();
                match flights.get_mut(key) {
                    Some(f) => {
                        if f.waiters >= self.max_waiters {
                            // A hot key must not become a head-of-line queue:
                            // run the work independently instead of waiting
                            // behind it.
                            Slot::Bypass
                        } else {
                            f.waiters += 1;
                            let (tx, rx) = oneshot::channel();
                            f.senders.push(tx);
                            Slot::Wait(rx)
                        }
                    }
                    None => Slot::NoFlight,
                }
            };
            match slot {
                Slot::Bypass => {
                    self.bypassed.fetch_add(1, Ordering::Relaxed);
                    return Ok((factory().await?, false));
                }
                Slot::Wait(rx) => {
                    // Decrement the waiter count on every exit, including a
                    // drop (the Python's `finally`).
                    let _guard = WaiterGuard { sf: self, key };
                    match rx.await {
                        Ok(result) => {
                            if result.is_ok() {
                                self.joined.fetch_add(1, Ordering::Relaxed);
                            }
                            return result.map(|r| (r, true));
                        }
                        // Both the leader's sender and the flight are gone:
                        // the leader died. Retry — possibly as the leader.
                        Err(_) => continue,
                    }
                }
                Slot::NoFlight => {}
            }

            // ---- leader path
            let guard = {
                let mut flights = self.flights.lock();
                if flights.len() >= self.max_flights {
                    None
                } else if flights.contains_key(key) {
                    // Raced with another leader between the two locks:
                    // retry, and this time join it if it is still there.
                    continue;
                } else {
                    flights.insert(
                        key.to_string(),
                        Flight {
                            waiters: 0,
                            senders: Vec::new(),
                        },
                    );
                    Some(LeaderGuard {
                        sf: self,
                        key: key.to_string(),
                        armed: true,
                    })
                }
            };
            let Some(mut guard) = guard else {
                self.bypassed.fetch_add(1, Ordering::Relaxed);
                return Ok((factory().await?, false));
            };
            self.leaders.fetch_add(1, Ordering::Relaxed);
            let outcome = factory().await;
            guard.publish(&outcome);
            return match outcome {
                Ok(r) => Ok((r, false)),
                Err(e) => Err(e),
            };
        }

        // Both attempts lost their leader; run independently rather than loop
        // forever under churn.
        self.bypassed.fetch_add(1, Ordering::Relaxed);
        Ok((factory().await?, false))
    }

    /// Like [`run`], but the caller's owned state (the request pipeline's
    /// `RequestContext`) is handed to the leader's work and returned alongside
    /// the result — the pipeline keeps using it for billing and logging on
    /// both the success and the error path. A joiner gets its own state back
    /// unchanged with `joined = true`; a joiner whose leader died retries
    /// (possibly becoming the leader), matching [`run`].
    ///
    /// `factory` consumes the state and returns `(outcome, state)`.
    pub async fn run_owned<T, F, Fut>(
        &self,
        key: &str,
        state: T,
        mut factory: F,
    ) -> (Result<FlightResult, E>, bool, T)
    where
        F: FnMut(T) -> Fut,
        Fut: Future<Output = (Result<FlightResult, E>, T)>,
    {
        let mut state = Some(state);
        for _attempt in 0..2 {
            // ---- waiter path
            let slot = {
                let mut flights = self.flights.lock();
                match flights.get_mut(key) {
                    Some(f) => {
                        if f.waiters >= self.max_waiters {
                            Slot::Bypass
                        } else {
                            f.waiters += 1;
                            let (tx, rx) = oneshot::channel();
                            f.senders.push(tx);
                            Slot::Wait(rx)
                        }
                    }
                    None => Slot::NoFlight,
                }
            };
            match slot {
                Slot::Bypass => {
                    self.bypassed.fetch_add(1, Ordering::Relaxed);
                    let (result, st) =
                        factory(state.take().expect("state taken once per attempt")).await;
                    return (result, false, st);
                }
                Slot::Wait(rx) => {
                    let _guard = WaiterGuard { sf: self, key };
                    match rx.await {
                        Ok(result) => {
                            if result.is_ok() {
                                self.joined.fetch_add(1, Ordering::Relaxed);
                            }
                            return (
                                result,
                                true,
                                state.take().expect("leader succeeded; state untouched"),
                            );
                        }
                        // The leader died; state is untouched — retry.
                        Err(_) => continue,
                    }
                }
                Slot::NoFlight => {}
            }

            // ---- leader path
            let guard = {
                let mut flights = self.flights.lock();
                if flights.len() >= self.max_flights {
                    None
                } else if flights.contains_key(key) {
                    continue;
                } else {
                    flights.insert(
                        key.to_string(),
                        Flight {
                            waiters: 0,
                            senders: Vec::new(),
                        },
                    );
                    Some(LeaderGuard {
                        sf: self,
                        key: key.to_string(),
                        armed: true,
                    })
                }
            };
            let Some(mut guard) = guard else {
                self.bypassed.fetch_add(1, Ordering::Relaxed);
                let (result, st) =
                    factory(state.take().expect("state taken once per attempt")).await;
                return (result, false, st);
            };
            self.leaders.fetch_add(1, Ordering::Relaxed);
            let (outcome, st) = factory(state.take().expect("state taken once per attempt")).await;
            guard.publish(&outcome);
            return (outcome, false, st);
        }

        self.bypassed.fetch_add(1, Ordering::Relaxed);
        let (result, st) = factory(state.take().expect("state taken once per attempt")).await;
        (result, false, st)
    }

    /// Number of flights currently in progress (`/admin/cache/stats`).
    pub fn active_flights(&self) -> usize {
        self.flights.lock().len()
    }
}

/// Decrements the per-flight waiter count whenever a waiter leaves the wait
/// (success, error, or its own future being dropped).
struct WaiterGuard<'a, E> {
    sf: &'a SingleFlight<E>,
    key: &'a str,
}

impl<E> Drop for WaiterGuard<'_, E> {
    fn drop(&mut self) {
        let mut flights = self.sf.flights.lock();
        if let Some(f) = flights.get_mut(self.key) {
            f.waiters = f.waiters.saturating_sub(1);
        }
    }
}

/// Owns the registered flight while the leader runs. Dropping it without
/// publishing (the leader's future was cancelled) removes the flight, which
/// drops the still-registered senders unsent — the waiters' receivers then
/// report the leader's death and they retry.
struct LeaderGuard<'a, E> {
    sf: &'a SingleFlight<E>,
    key: String,
    armed: bool,
}

impl<E: Clone> LeaderGuard<'_, E> {
    fn publish(&mut self, outcome: &Result<FlightResult, E>) {
        let mut flights = self.sf.flights.lock();
        if let Some(flight) = flights.remove(&self.key) {
            for tx in flight.senders {
                let msg = match outcome {
                    Ok(r) => Ok(r.clone()),
                    Err(e) => Err(e.clone()),
                };
                // A dropped waiter is fine.
                let _ = tx.send(msg);
            }
        }
        self.armed = false;
    }
}

impl<E> Drop for LeaderGuard<'_, E> {
    fn drop(&mut self) {
        if self.armed {
            self.sf.flights.lock().remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Notify;

    fn fr(n: i64) -> FlightResult {
        FlightResult {
            payload: serde_json::json!({"n": n}),
            cost: n as f64,
            ..Default::default()
        }
    }

    /// Spin until the flight for *key* is registered / has *n* waiters.
    async fn until(sf: &SingleFlight<String>, key: &str, want_waiters: Option<usize>) {
        for _ in 0..100_000 {
            let hit = {
                let flights = sf.flights.lock();
                match flights.get(key) {
                    Some(f) => match want_waiters {
                        Some(n) => f.waiters == n,
                        None => true,
                    },
                    None => false,
                }
            };
            if hit {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("singleflight state never reached");
    }

    #[tokio::test]
    async fn leader_runs_once_and_waiters_join_it() {
        let sf = Arc::new(SingleFlight::<String>::new(64, 64));
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicU64::new(0));

        let sf_l = sf.clone();
        let gate_l = gate.clone();
        let calls_l = calls.clone();
        let leader = tokio::spawn(async move {
            sf_l.run("k", move || {
                let gate = gate_l.clone();
                let calls = calls_l.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    gate.notified().await;
                    Ok::<_, String>(fr(1))
                }
            })
            .await
        });
        until(&sf, "k", Some(0)).await;

        let sf_j = sf.clone();
        let calls_j = calls.clone();
        let joiner = tokio::spawn(async move {
            sf_j.run("k", move || {
                let calls = calls_j.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, String>(fr(2))
                }
            })
            .await
        });
        until(&sf, "k", Some(1)).await;

        gate.notify_one();
        let (lr, lj) = leader.await.unwrap().unwrap();
        let (jr, jj) = joiner.await.unwrap().unwrap();
        assert_eq!(lr.payload, fr(1).payload);
        assert!(!lj, "the leader is not a joiner");
        assert_eq!(
            jr.payload,
            fr(1).payload,
            "waiter served the leader's result"
        );
        assert!(jj, "the waiter reports joined");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "factory ran exactly once");
        assert_eq!(sf.leaders.load(Ordering::Relaxed), 1);
        assert_eq!(sf.joined.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn leader_error_is_shared_with_waiters() {
        let sf = Arc::new(SingleFlight::<String>::new(64, 64));
        let gate = Arc::new(Notify::new());
        let sf_l = sf.clone();
        let gate_l = gate.clone();
        let leader = tokio::spawn(async move {
            sf_l.run("k", move || {
                let gate = gate_l.clone();
                async move {
                    gate.notified().await;
                    Err::<FlightResult, _>("boom".to_string())
                }
            })
            .await
        });
        until(&sf, "k", Some(0)).await;

        let sf_j = sf.clone();
        let joiner =
            tokio::spawn(async move { sf_j.run("k", || async { Ok::<_, String>(fr(9)) }).await });
        until(&sf, "k", Some(1)).await;

        gate.notify_one();
        assert_eq!(leader.await.unwrap().unwrap_err(), "boom");
        assert_eq!(joiner.await.unwrap().unwrap_err(), "boom");
        assert_eq!(
            sf.joined.load(Ordering::Relaxed),
            0,
            "shared error is not a completed join"
        );
    }

    #[tokio::test]
    async fn abandoned_leader_lets_a_waiter_take_over() {
        let sf = Arc::new(SingleFlight::<String>::new(64, 64));
        let sf_l = sf.clone();
        let leader = tokio::spawn(async move {
            sf_l.run("k", || async {
                std::future::pending::<()>().await;
                Ok::<_, String>(fr(1))
            })
            .await
        });
        until(&sf, "k", Some(0)).await;

        let sf_j = sf.clone();
        let joiner =
            tokio::spawn(async move { sf_j.run("k", || async { Ok::<_, String>(fr(7)) }).await });
        until(&sf, "k", Some(1)).await;

        leader.abort();
        let (res, joined) = joiner.await.unwrap().unwrap();
        assert_eq!(res.payload, fr(7).payload);
        assert!(!joined, "the retry became the leader");
        assert_eq!(sf.leaders.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn max_waiters_bypasses_instead_of_queueing() {
        let sf = Arc::new(SingleFlight::<String>::new(64, 0));
        let gate = Arc::new(Notify::new());
        let sf_l = sf.clone();
        let gate_l = gate.clone();
        let leader = tokio::spawn(async move {
            sf_l.run("k", move || {
                let gate = gate_l.clone();
                async move {
                    gate.notified().await;
                    Ok::<_, String>(fr(1))
                }
            })
            .await
        });
        until(&sf, "k", Some(0)).await;

        let (res, joined) = sf
            .run("k", || async { Ok::<_, String>(fr(2)) })
            .await
            .unwrap();
        assert_eq!(res.payload, fr(2).payload);
        assert!(!joined);
        assert_eq!(sf.bypassed.load(Ordering::Relaxed), 1);

        gate.notify_one();
        leader.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn run_owned_returns_the_callers_state_on_both_sides() {
        let sf = Arc::new(SingleFlight::<String>::new(64, 64));
        let gate = Arc::new(Notify::new());
        let sf_l = sf.clone();
        let gate_l = gate.clone();
        let leader = tokio::spawn(async move {
            sf_l.run_owned("k", "leader-ctx".to_string(), move |ctx| {
                let gate = gate_l.clone();
                async move {
                    gate.notified().await;
                    (Ok(fr(1)), ctx)
                }
            })
            .await
        });
        until(&sf, "k", Some(0)).await;

        let sf_j = sf.clone();
        let joiner = tokio::spawn(async move {
            sf_j.run_owned("k", "joiner-ctx".to_string(), |ctx| async move {
                (Ok(fr(9)), ctx)
            })
            .await
        });
        until(&sf, "k", Some(1)).await;
        gate.notify_one();

        let (lres, ljoined, lctx) = leader.await.unwrap();
        assert_eq!(lres.unwrap().payload, fr(1).payload);
        assert!(!ljoined);
        assert_eq!(lctx, "leader-ctx");
        let (jres, jjoined, jctx) = joiner.await.unwrap();
        assert_eq!(jres.unwrap().payload, fr(1).payload);
        assert!(jjoined);
        assert_eq!(jctx, "joiner-ctx", "a joiner keeps its own state");
        assert_eq!(sf.active_flights(), 0);
    }

    #[tokio::test]
    async fn max_flights_bypasses_new_keys() {
        let sf = Arc::new(SingleFlight::<String>::new(1, 64));
        let gate = Arc::new(Notify::new());
        let sf_l = sf.clone();
        let gate_l = gate.clone();
        let leader = tokio::spawn(async move {
            sf_l.run("a", move || {
                let gate = gate_l.clone();
                async move {
                    gate.notified().await;
                    Ok::<_, String>(fr(1))
                }
            })
            .await
        });
        until(&sf, "a", Some(0)).await;

        let (res, joined) = sf
            .run("b", || async { Ok::<_, String>(fr(5)) })
            .await
            .unwrap();
        assert_eq!(res.payload, fr(5).payload);
        assert!(!joined);
        assert_eq!(sf.bypassed.load(Ordering::Relaxed), 1);

        gate.notify_one();
        leader.await.unwrap().unwrap();
    }
}

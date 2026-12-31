use super::*;

#[test]
fn circuit_breaker_windows_escalate() {
    let now = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(100));
    let n = now.clone();
    let mut cb = CircuitBreaker::with_clock(
        1.0,
        60.0,
        Box::new(move || n.load(std::sync::atomic::Ordering::Relaxed) as f64),
    );
    assert!(!cb.blocked("t"));
    cb.trip("t");
    assert_eq!(cb.streak("t"), 1);
    assert!(cb.blocked("t"));
    // Window elapses: unblocked, streak persists.
    now.store(102, std::sync::atomic::Ordering::Relaxed);
    assert!(!cb.blocked("t"));
    assert_eq!(cb.streak("t"), 1);
    // Next trip waits longer.
    cb.trip("t");
    now.store(103, std::sync::atomic::Ordering::Relaxed);
    assert!(cb.blocked("t"), "second window is 2s, still blocked at +1");
    // Dead is permanent until clear.
    cb.mark_dead("t");
    assert!(cb.blocked("t"));
    assert!(cb.dead("t"));
    cb.clear("t");
    assert!(!cb.blocked("t") && !cb.dead("t") && cb.streak("t") == 0);
}

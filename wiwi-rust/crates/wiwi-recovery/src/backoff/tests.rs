use super::*;

#[test]
fn backoff_math() {
    let b = Backoff::new(0.5, 30.0);
    assert_eq!(b.delay(0, None), 0.5);
    assert_eq!(b.delay(2, None), 2.0);
    // retry_after competes with the exponential floor and is capped.
    assert_eq!(b.delay(0, Some(5.0)), 5.0);
    assert_eq!(b.delay(10, Some(5.0)), 30.0); // exp floor (512) wins, capped
    assert_eq!(b.delay(1, Some(500.0)), 30.0); // capped
    assert_eq!(b.delay(0, Some(0.0)), 0.5); // zero retry_after ignored
    assert_eq!(b.delay(0, Some(-1.0)), 0.5); // negative ignored
                                             // Jitter only adds.
    let bj = Backoff::with_jitter(1.0, 10.0, 0.25);
    let d = bj.delay(0, None);
    assert!((1.0..=1.25).contains(&d));
}

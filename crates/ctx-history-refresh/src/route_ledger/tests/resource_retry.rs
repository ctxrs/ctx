use super::*;

#[test]
fn resource_failures_keep_backoff_across_events_during_and_between_attempts() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(29);
    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let mut now = 250;
    for (index, delay) in [10_000, 20_000, 40_000, 80_000, 160_000, 300_000, 300_000]
        .into_iter()
        .enumerate()
    {
        let admission = ledger.admit_next(now).unwrap();
        let sequence = 2 + index as u64 * 2;
        ledger.record_event(route.clone(), watermark(1, sequence), now + 1);
        assert_eq!(ledger.resource_failure(&admission, now + 2), Some(delay));
        let due = now + 2 + delay;
        ledger.record_event(route.clone(), watermark(1, sequence + 1), now + 3);
        assert_eq!(ledger.next_due_at_ms(), Some(due));
        assert!(ledger.admit_next(due - 1).is_none());
        now = due;
    }
    let recovered = ledger.admit_next(now).unwrap();
    assert!(ledger.acknowledge(&recovered, now));
    ledger.record_event(route, watermark(1, 99), now + 1);
    let next = ledger.admit_next(now + 2_000).unwrap();
    assert_eq!(ledger.resource_failure(&next, now + 2_001), Some(10_000));
}

#[test]
fn retryable_failures_keep_backoff_across_events_during_attempt() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(17);

    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let first = ledger.admit_next(250).unwrap();
    ledger.record_event(route.clone(), watermark(1, 2), 300);

    assert_eq!(ledger.retryable_failure(&first, 301), Some(10_000));
    assert_eq!(ledger.next_due_at_ms(), Some(10_301));
    assert!(ledger.admit_next(10_300).is_none());

    let second = ledger.admit_next(10_301).unwrap();
    assert_eq!(second.route(), &route);
    assert_eq!(second.watermark(), watermark(1, 2));

    ledger.record_event(route.clone(), watermark(1, 3), 10_310);
    assert_eq!(ledger.retryable_failure(&second, 10_320), Some(20_000));
    assert_eq!(ledger.next_due_at_ms(), Some(30_320));
    assert!(ledger.admit_next(30_319).is_none());

    let recovered = ledger.admit_next(30_320).unwrap();
    assert_eq!(recovered.watermark(), watermark(1, 3));
    assert!(ledger.acknowledge(&recovered, 30_320));
    assert!(ledger.is_empty());

    ledger.record_event(route, watermark(1, 4), 30_330);
    let after_recovery = ledger.admit_next(32_320).unwrap();
    assert_eq!(
        ledger.retryable_failure(&after_recovery, 32_325),
        Some(10_000)
    );
}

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

#[test]
fn retryable_failures_back_off_exponentially_and_cap_at_five_minutes() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(8);
    let expected_delays = [10_000, 20_000, 40_000, 80_000, 160_000, 300_000, 300_000];

    ledger.record_event(route, watermark(1, 1), 0);
    let mut now_ms = 250;
    for expected_delay in expected_delays {
        let admission = ledger.admit_next(now_ms).unwrap();
        assert_eq!(
            ledger.retryable_failure(&admission, now_ms),
            Some(expected_delay)
        );
        let due_at_ms = now_ms + expected_delay;
        assert_eq!(ledger.next_due_at_ms(), Some(due_at_ms));
        assert!(ledger.admit_next(due_at_ms - 1).is_none());
        now_ms = due_at_ms;
    }
}

#[test]
fn permanent_failure_requires_a_newer_event_or_an_explicit_seed() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(9);

    ledger.record_event(route.clone(), watermark(4, 10), 0);
    let first = ledger.admit_next(250).unwrap();
    assert!(ledger.permanent_failure(&first));
    assert_eq!(ledger.next_due_at_ms(), None);
    assert!(!ledger.record_event(route.clone(), watermark(4, 10), 500));
    assert!(!ledger.record_event(route.clone(), watermark(3, u64::MAX), 500));
    assert_eq!(ledger.next_due_at_ms(), None);

    assert!(ledger.record_event(route.clone(), watermark(4, 11), 1_000));
    assert_eq!(ledger.next_due_at_ms(), Some(1_250));
    let second = ledger.admit_next(1_250).unwrap();
    assert!(ledger.permanent_failure(&second));

    ledger.seed_exact_routes([route.clone()], watermark(4, 11), 2_000);
    assert_eq!(ledger.next_due_at_ms(), Some(2_250));
    let seeded = ledger.admit_next(2_250).unwrap();
    assert_eq!(seeded.route(), &route);
    assert_eq!(seeded.watermark(), watermark(4, 11));
}

#[test]
fn wall_clock_rollback_clamps_retry_backoff_without_stalling_or_busy_looping() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(60);

    let future_now = 10_000_000;
    ledger.record_event(route.clone(), watermark(1, 1), future_now);
    let admission = ledger.admit_next(future_now + 250).unwrap();
    assert_eq!(
        ledger.retryable_failure(&admission, future_now + 300),
        Some(10_000)
    );
    assert_eq!(ledger.next_due_at_ms(), Some(future_now + 10_300));

    // Wall clock rolls back by ~9,990 seconds.
    let rolled_back_now = 10_000;
    assert_eq!(ledger.next_due_in_ms(rolled_back_now), Some(10_000));
    assert!(ledger.due_routes(rolled_back_now, 4).is_empty());
    assert!(ledger.admit_next(rolled_back_now + 9_999).is_none());
    let retried = ledger.admit_next(rolled_back_now + 10_000).unwrap();
    assert_eq!(retried.route(), &route);

    // Roll back again while in-flight, with a concurrent event recorded before rollback.
    ledger.record_event(route.clone(), watermark(1, 2), rolled_back_now + 10_050);
    assert_eq!(ledger.retryable_failure(&retried, 5_000), Some(20_000));
    assert_eq!(ledger.next_due_in_ms(5_000), Some(20_000));
    assert!(ledger.admit_next(24_999).is_none());
    assert!(ledger.admit_next(25_000).is_some());
}

#[test]
fn route_failure_and_acknowledgement_state_is_independent() {
    let mut ledger = DirtySourceRoutes::default();
    let blocked = route(13);
    let healthy = route(14);

    ledger.record_event(blocked.clone(), watermark(1, 1), 0);
    ledger.record_event(healthy.clone(), watermark(1, 1), 0);
    let blocked_admission = ledger.admit_next(250).unwrap();
    let healthy_admission = ledger.admit_next(250).unwrap();
    assert_eq!(blocked_admission.route(), &blocked);
    assert_eq!(healthy_admission.route(), &healthy);

    assert!(ledger.permanent_failure(&blocked_admission));
    assert!(ledger.acknowledge(&healthy_admission, 250));
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger.next_due_at_ms(), None);

    ledger.seed_exact_routes([blocked.clone()], watermark(1, 1), 1_000);
    let reactivated = ledger.admit_next(1_250).unwrap();
    assert_eq!(reactivated.route(), &blocked);
    assert!(ledger.acknowledge(&reactivated, 1_250));
    assert!(ledger.is_empty());
}

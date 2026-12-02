use super::*;

#[test]
fn debounce_moves_with_events_but_never_exceeds_first_event_max_latency() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(1);

    assert!(ledger.record_event(route.clone(), watermark(1, 1), 1_000));
    assert_eq!(ledger.next_due_at_ms(), Some(1_250));
    assert!(ledger.record_event(route.clone(), watermark(1, 2), 1_400));
    assert_eq!(ledger.next_due_at_ms(), Some(1_650));
    assert!(ledger.record_event(route.clone(), watermark(1, 3), 2_900));
    assert_eq!(ledger.next_due_at_ms(), Some(3_000));
    assert!(ledger.admit_next(2_999).is_none());
    assert_eq!(
        ledger
            .admit_next(3_000)
            .map(|admission| admission.watermark()),
        Some(watermark(1, 3))
    );
}

#[test]
fn steady_appends_bound_publication_admissions_and_preserve_freshness() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(50);
    let mut oldest_unpublished = None;
    let mut publications = Vec::new();
    for now in (0..=10_000).step_by(50) {
        if now % 500 == 0 {
            ledger.record_event(route.clone(), watermark(1, now + 1), now);
            oldest_unpublished.get_or_insert(now);
        }
        if let Some(admitted) = ledger.admit_next(now) {
            assert!(now - oldest_unpublished.take().unwrap() <= 2_000);
            assert!(ledger.acknowledge(&admitted, now));
            publications.push(now);
        }
    }
    assert_eq!(publications, [250, 2_250, 4_250, 6_250, 8_250]);
    let last = ledger.admit_next(10_250).unwrap();
    assert!(ledger.acknowledge(&last, 10_250));
    assert!(ledger.is_empty());
    // A new explicit request still bypasses the automatic cadence.
    ledger.seed_exact_routes([route], watermark(1, 20_000), 10_300);
    assert!(ledger.admit_next(10_550).is_some());
}

#[test]
fn event_arriving_during_admission_remains_dirty_until_the_next_capture() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(6);

    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let first = ledger.admit_next(250).unwrap();
    ledger.record_event(route.clone(), watermark(1, 2), 300);

    assert!(!ledger.acknowledge(&first, 300));
    assert_eq!(ledger.next_due_at_ms(), Some(2_300));
    assert!(ledger.admit_next(2_299).is_none());
    let second = ledger.admit_next(2_300).unwrap();
    assert_eq!(second.route(), &route);
    assert_eq!(second.watermark(), watermark(1, 2));
}

#[test]
fn event_during_work_reenters_equal_time_fairness_at_the_tail() {
    let mut ledger = DirtySourceRoutes::default();
    let first = route(18);
    let waiting = route(19);

    ledger.record_event(first.clone(), watermark(1, 1), 0);
    let admitted = ledger.admit_next(250).unwrap();
    ledger.record_event(waiting.clone(), watermark(1, 2), 300);
    ledger.record_event(first.clone(), watermark(1, 3), 300);
    assert!(!ledger.acknowledge(&admitted, 300));

    assert_eq!(ledger.admit_next(550).unwrap().route(), &waiting);
    assert_eq!(ledger.admit_next(2_300).unwrap().route(), &first);
}

#[test]
fn safety_seed_bypasses_cadence_only_for_clean_peers() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(51);
    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let first = ledger.admit_next(250).unwrap();
    assert!(ledger.acknowledge(&first, 250));

    assert_eq!(
        ledger.seed_clean_exact_routes([route.clone()], watermark(1, 2), 300),
        1
    );
    let safety = ledger.admit_next(550).unwrap();
    assert!(ledger.acknowledge(&safety, 550));

    ledger.record_event(route.clone(), watermark(1, 3), 600);
    assert_eq!(
        ledger.seed_clean_exact_routes([route], watermark(1, 3), 700),
        0
    );
    assert_eq!(ledger.next_due_at_ms(), Some(2_550));
}

#[test]
fn slow_refresh_under_continuous_events_waits_scaled_quiet_window_after_completion() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(52);

    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let first = ledger.admit_next(250).unwrap();
    // Continuous events arrive throughout a 5 s refresh (first_event_at_ms = 300).
    for (seq, ts) in [(2, 300), (3, 1_000), (4, 2_500), (5, 5_000)] {
        ledger.record_event(route.clone(), watermark(1, seq), ts);
    }

    // Completing at t = 5_250 gives a 5_000 ms duration -> 20_000 ms quiet window.
    assert!(!ledger.acknowledge(&first, 5_250));
    assert_eq!(ledger.next_due_at_ms(), Some(25_250));
    // Further continuous events must not pull due time back toward first_event_at_ms + 2_000.
    for (seq, ts) in [(6, 6_000), (7, 15_000), (8, 25_000)] {
        ledger.record_event(route.clone(), watermark(1, seq), ts);
        assert_eq!(ledger.next_due_at_ms(), Some(25_250));
    }
    assert!(ledger.admit_next(25_249).is_none());
    let second = ledger.admit_next(25_250).unwrap();
    assert_eq!(second.watermark(), watermark(1, 8));

    // A 10 s refresh caps the post-completion quiet window at 30 s.
    ledger.record_event(route.clone(), watermark(1, 9), 25_300);
    assert!(!ledger.acknowledge(&second, 35_250));
    assert_eq!(ledger.next_due_at_ms(), Some(65_250));
    assert!(ledger.admit_next(65_249).is_none());
    assert!(ledger.admit_next(65_250).is_some());
}

#[test]
fn event_delivered_after_handoff_fence_survives_generation_acknowledgement() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(42);

    ledger.record_event(route.clone(), watermark(3, 1), 0);
    let admission = ledger.admit_next(250).unwrap();
    ledger.record_event(route.clone(), watermark(3, 2), 300);
    let handoff_fence = ledger.seen_watermark(&route).unwrap();
    ledger.record_event(route.clone(), watermark(3, 3), 350);
    let coverage = VerifiedSourceRefreshRouteBoundary::for_test(&route, handoff_fence);

    assert!(!ledger.acknowledge_generation_coverage(&admission, &coverage, 350));
    assert_eq!(ledger.covered_watermark(&route), Some(watermark(3, 2)));
    assert_eq!(ledger.next_due_at_ms(), Some(2_350));
    let successor = ledger.admit_next(2_350).unwrap();
    assert_eq!(successor.watermark(), watermark(3, 3));
}

#[test]
fn fast_refresh_under_200ms_does_not_add_extra_duration_delay() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(53);

    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let first = ledger.admit_next(250).unwrap();
    // 100 ms refresh: duration * 4 = 400 ms < 2_000 ms, so only the base 2 s cadence applies.
    assert!(ledger.acknowledge(&first, 350));

    // After an idle gap past the 2 s window, a fresh event admits after normal 250 ms debounce.
    ledger.record_event(route.clone(), watermark(1, 2), 5_000);
    assert_eq!(ledger.next_due_at_ms(), Some(5_250));
    let second = ledger.admit_next(5_250).unwrap();
    ledger.record_event(route, watermark(1, 3), 5_300);
    assert!(!ledger.acknowledge(&second, 5_350));
    assert_eq!(ledger.next_due_at_ms(), Some(7_350));
}

#[test]
fn wall_clock_rollback_clamps_debounce_and_coalescing_without_stalling_or_busy_looping() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(61);

    // Debounce rollback: route marked dirty at future time, then clock jumps back.
    let future_now = 10_000_000;
    ledger.record_event(route.clone(), watermark(1, 1), future_now);
    assert_eq!(ledger.next_due_at_ms(), Some(future_now + DEBOUNCE_MS));

    let rolled_back_now = 1_000;
    assert_eq!(ledger.next_due_in_ms(rolled_back_now), Some(DEBOUNCE_MS));
    assert!(ledger
        .admit_next(rolled_back_now + DEBOUNCE_MS - 1)
        .is_none());
    let first = ledger.admit_next(rolled_back_now + DEBOUNCE_MS).unwrap();

    // Slow refresh (5s -> 20s cooldown) completed at future time, followed by a rollback.
    let slow_route = route;
    let _ = ledger.acknowledge(&first, rolled_back_now + DEBOUNCE_MS);
    ledger.record_event(slow_route.clone(), watermark(1, 2), future_now);
    let second = ledger.admit_next(future_now + DEBOUNCE_MS).unwrap();
    ledger.record_event(slow_route.clone(), watermark(1, 3), future_now + 1_000);
    assert!(!ledger.acknowledge(&second, future_now + DEBOUNCE_MS + 5_000));
    assert_eq!(
        ledger.next_due_at_ms(),
        Some(future_now + DEBOUNCE_MS + 25_000)
    );

    // Clock jumps back by ~10,000s: deadline clamps to bounded 20s cooldown, not 0ms or 10,000s.
    let after_rollback = 5_000;
    assert_eq!(ledger.next_due_in_ms(after_rollback), Some(20_000));
    assert!(ledger.due_routes(after_rollback, 4).is_empty());
    assert!(ledger.admit_next(after_rollback + 19_999).is_none());
    let third = ledger.admit_next(after_rollback + 20_000).unwrap();
    assert_eq!(third.route(), &slow_route);

    // Clean route with future coalesce window also clamps on rollback when a new event arrives.
    assert!(ledger.acknowledge(&third, future_now + 25_000));
    assert!(ledger.is_empty());
    ledger.record_event(slow_route.clone(), watermark(1, 4), 2_000);
    assert_eq!(
        ledger.next_due_in_ms(2_000),
        Some(MAX_POST_COMPLETION_COALESCE_MS)
    );
    assert!(ledger
        .admit_next(2_000 + MAX_POST_COMPLETION_COALESCE_MS - 1)
        .is_none());
    assert!(ledger
        .admit_next(2_000 + MAX_POST_COMPLETION_COALESCE_MS)
        .is_some());
}

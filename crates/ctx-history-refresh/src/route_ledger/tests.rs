mod coalescing;
mod resource_retry;
use super::*;

fn route(byte: u8) -> SourceRouteIdentity {
    SourceRouteIdentity::from_sha256(format!("{byte:02x}").repeat(32)).unwrap()
}

fn watermark(watcher_epoch: u64, sequence: u64) -> EventWatermark {
    EventWatermark::new(watcher_epoch, sequence)
}

#[test]
fn empty_ledger_is_idle_without_a_due_time() {
    let mut ledger = DirtySourceRoutes::default();

    assert!(ledger.is_empty());
    assert_eq!(ledger.len(), 0);
    assert_eq!(ledger.next_due_at_ms(), None);
    assert!(ledger.admit_next(u64::MAX).is_none());

    ledger.seed_exact_routes(Vec::new(), watermark(1, 0), 10);
    assert!(ledger.is_empty());
    assert_eq!(ledger.next_due_at_ms(), None);
}

#[test]
fn safety_seed_deduplicates_pending_and_permanently_blocked_work() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(9);
    let watermark = watermark(1, 1);

    assert_eq!(
        ledger.seed_clean_exact_routes([route.clone()], watermark, 100),
        1
    );
    assert_eq!(
        ledger.seed_clean_exact_routes([route.clone()], watermark, 110),
        0
    );
    let admission = ledger.admit_next(350).expect("safety admission");
    assert!(ledger.permanent_failure(&admission));
    assert_eq!(ledger.next_due_at_ms(), None);

    assert_eq!(ledger.seed_clean_exact_routes([route], watermark, 400), 0);
    assert_eq!(ledger.next_due_at_ms(), None);
}

#[test]
fn exact_route_events_coalesce_monotonically() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(2);

    assert!(ledger.record_event(route.clone(), watermark(7, 10), 100));
    assert!(!ledger.record_event(route.clone(), watermark(7, 10), 200));
    assert!(!ledger.record_event(route.clone(), watermark(7, 9), 300));
    assert!(!ledger.record_event(route.clone(), watermark(6, u64::MAX), 400));
    assert_eq!(ledger.next_due_at_ms(), Some(350));

    assert!(ledger.record_event(route.clone(), watermark(8, 0), 500));
    assert_eq!(ledger.next_due_at_ms(), Some(750));
    let admission = ledger.admit_next(750).unwrap();
    assert_eq!(admission.route(), &route);
    assert_eq!(admission.watermark(), watermark(8, 0));
    assert!(ledger.acknowledge(&admission, 750));

    assert!(!ledger.record_event(route, watermark(7, u64::MAX), 1_000));
    assert!(ledger.is_empty());
}

#[test]
fn watcher_epoch_advance_rejects_older_events_for_unseen_routes() {
    let mut ledger = DirtySourceRoutes::default();
    let seeded = route(15);
    let unseen = route(16);

    ledger.seed_exact_routes([seeded], watermark(2, 0), 100);

    assert!(!ledger.record_event(unseen.clone(), watermark(1, u64::MAX), 200));
    assert_eq!(ledger.len(), 1);
    assert!(ledger.record_event(unseen, watermark(2, 1), 200));
    assert_eq!(ledger.len(), 2);
}

#[test]
fn admission_is_fair_and_oldest_first() {
    let mut ledger = DirtySourceRoutes::default();
    let oldest = route(3);
    let middle = route(4);
    let newest = route(5);

    ledger.record_event(newest.clone(), watermark(1, 3), 30);
    ledger.record_event(oldest.clone(), watermark(1, 1), 10);
    ledger.record_event(middle.clone(), watermark(1, 2), 20);

    assert_eq!(ledger.admit_next(1_000).unwrap().route(), &oldest);
    assert_eq!(ledger.admit_next(1_000).unwrap().route(), &middle);
    assert_eq!(ledger.admit_next(1_000).unwrap().route(), &newest);
    assert!(ledger.admit_next(1_000).is_none());
}

#[test]
fn due_route_batch_is_bounded_and_admitted_atomically() {
    let mut ledger = DirtySourceRoutes::default();
    let routes = BTreeSet::from([route(20), route(21), route(22)]);
    for route in &routes {
        ledger.record_event(route.clone(), watermark(1, 1), 0);
    }

    let batch = ledger.due_routes(250, 2);
    assert_eq!(batch.len(), 2);
    let admissions = ledger
        .admit_exact_routes(&batch, 250)
        .expect("bounded batch admission");
    assert_eq!(admissions.len(), 2);
    assert_eq!(ledger.due_routes(250, 2).len(), 1);

    let invalid = BTreeSet::from([route(22), route(23)]);
    assert!(ledger.admit_exact_routes(&invalid, 250).is_none());
    assert_eq!(ledger.due_routes(250, 2), BTreeSet::from([route(22)]));
}

#[test]
fn due_route_batch_matches_oldest_first_single_route_priority() {
    let mut ledger = DirtySourceRoutes::default();
    let oldest = route(40);
    let equal_time_older = route(30);
    let equal_time_newer = route(20);
    let newest = route(10);

    ledger.record_event(oldest.clone(), watermark(1, 1), 0);
    ledger.record_event(equal_time_older.clone(), watermark(1, 2), 10);
    ledger.record_event(equal_time_newer.clone(), watermark(1, 3), 10);
    ledger.record_event(newest.clone(), watermark(1, 4), 20);

    assert_eq!(ledger.next_due_route(270), Some(oldest.clone()));
    let batch = ledger.due_routes(270, 2);
    assert_eq!(
        batch,
        BTreeSet::from([oldest.clone(), equal_time_older.clone()])
    );
    ledger
        .admit_exact_routes(&batch, 270)
        .expect("oldest-first batch admission");
    assert_eq!(
        ledger.due_routes(270, 2),
        BTreeSet::from([equal_time_newer, newest])
    );
}

#[test]
fn matching_generation_certificate_covers_event_delivered_during_capture() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(41);

    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let admission = ledger.admit_next(250).unwrap();
    ledger.record_event(route.clone(), watermark(1, 2), 300);
    let handoff_fence = ledger.seen_watermark(&route).unwrap();
    let coverage = VerifiedSourceRefreshRouteBoundary::for_test(&route, handoff_fence);

    assert!(ledger.acknowledge_generation_coverage(&admission, &coverage, 300));
    assert_eq!(ledger.covered_watermark(&route), Some(watermark(1, 2)));
    assert!(ledger.is_empty());
    assert!(!ledger.record_event(route, watermark(1, 2), 400));
}

#[test]
fn verified_generation_coverage_rejects_wrong_route_and_future_fence() {
    let mut ledger = DirtySourceRoutes::default();
    let selected_route = route(43);
    let other = route(44);

    ledger.record_event(selected_route.clone(), watermark(2, 5), 0);
    let admission = ledger.admit_next(250).unwrap();
    let wrong_route = VerifiedSourceRefreshRouteBoundary::for_test(&other, watermark(2, 5));
    assert!(!ledger.acknowledge_generation_coverage(&admission, &wrong_route, 250));
    let future = VerifiedSourceRefreshRouteBoundary::for_test(&selected_route, watermark(2, 6));
    assert!(!ledger.acknowledge_generation_coverage(&admission, &future, 250));
    assert_eq!(ledger.covered_watermark(&selected_route), None);
    assert_eq!(ledger.len(), 1);
}

#[test]
fn stale_acknowledgement_cannot_clear_a_newer_admission() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(7);

    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let stale = ledger.admit_next(250).unwrap();
    ledger.record_event(route.clone(), watermark(1, 2), 300);
    assert!(!ledger.acknowledge(&stale, 300));

    let current = ledger.admit_next(2_300).unwrap();
    assert!(!ledger.acknowledge(&stale, 2_300));
    assert_eq!(ledger.len(), 1);
    assert!(ledger.acknowledge(&current, 2_300));
    assert!(ledger.is_empty());
}

#[test]
fn stale_generation_acknowledgement_cannot_clear_a_newer_admission() {
    let mut ledger = DirtySourceRoutes::default();
    let route = route(45);

    ledger.record_event(route.clone(), watermark(1, 1), 0);
    let stale = ledger.admit_next(250).unwrap();
    ledger.record_event(route.clone(), watermark(1, 2), 300);
    assert!(!ledger.acknowledge(&stale, 300));
    let current = ledger.admit_next(2_300).unwrap();
    let coverage = VerifiedSourceRefreshRouteBoundary::for_test(&route, watermark(1, 2));

    assert!(!ledger.acknowledge_generation_coverage(&stale, &coverage, 2_300));
    assert_eq!(ledger.len(), 1);
    assert!(ledger.acknowledge(&current, 2_300));
}

#[test]
fn restart_or_overflow_seed_marks_only_the_exact_provided_routes_dirty() {
    let mut ledger = DirtySourceRoutes::default();
    let first = route(10);
    let omitted = route(11);
    let second = route(12);

    ledger.seed_exact_routes([first.clone(), second.clone()], watermark(20, 0), 100);

    assert_eq!(ledger.len(), 2);
    let admitted_first = ledger.admit_next(350).unwrap();
    let admitted_second = ledger.admit_next(350).unwrap();
    assert_eq!(admitted_first.route(), &first);
    assert_eq!(admitted_second.route(), &second);
    assert_ne!(admitted_first.route(), &omitted);
    assert_ne!(admitted_second.route(), &omitted);
    assert!(ledger.admit_next(350).is_none());
}

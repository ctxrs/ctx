use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use ctx_history_index::SourceRouteIdentity;

use super::engine::VerifiedSourceRefreshRouteBoundary;

mod backoff;
use backoff::retry_delay_ms;

const DEBOUNCE_MS: u64 = 250;
const MAX_EVENT_LATENCY_MS: u64 = 2_000;
const POST_COMPLETION_COALESCE_DURATION_MULTIPLIER: u64 = 4;
const MAX_POST_COMPLETION_COALESCE_MS: u64 = 30_000;

fn post_completion_coalesce_ms(refresh_duration_ms: u64) -> u64 {
    refresh_duration_ms
        .saturating_mul(POST_COMPLETION_COALESCE_DURATION_MULTIPLIER)
        .clamp(MAX_EVENT_LATENCY_MS, MAX_POST_COMPLETION_COALESCE_MS)
}

/// Monotonic position in one watcher's event stream.
///
/// A new watcher epoch supersedes every sequence from an older epoch. Within
/// an epoch, only a strictly greater sequence represents new work.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct EventWatermark {
    pub watcher_epoch: u64,
    pub sequence: u64,
}

impl EventWatermark {
    pub const fn new(watcher_epoch: u64, sequence: u64) -> Self {
        Self {
            watcher_epoch,
            sequence,
        }
    }
}

/// One exact route admitted for future capture and publication verification.
///
/// The private revision and admission identifier bind a completion to the
/// precise dirty observation admitted by the ledger. A caller may inspect the
/// exact route and event watermark, but cannot manufacture a valid admission.
#[derive(Debug)]
pub(super) struct DirtySourceRouteAdmission {
    route: SourceRouteIdentity,
    watermark: EventWatermark,
    dirty_revision: u64,
    admission_id: u64,
    admitted_at_ms: u64,
}

impl DirtySourceRouteAdmission {
    pub(super) fn route(&self) -> &SourceRouteIdentity {
        &self.route
    }

    #[cfg(test)]
    pub(super) fn watermark(&self) -> EventWatermark {
        self.watermark
    }
}

#[derive(Debug)]
struct InFlightAdmission {
    dirty_revision: u64,
    admission_id: u64,
}

#[derive(Debug)]
struct DirtyRouteState {
    dirty_revision: u64,
    dirty_order: u64,
    first_event_at_ms: u64,
    last_event_at_ms: u64,
    consecutive_retry_failures: u32,
    retry_not_before_ms: Option<u64>,
    permanently_blocked: bool,
    in_flight: Option<InFlightAdmission>,
}

#[derive(Clone, Copy, Debug, Default)]
struct CoalesceWindow {
    until_ms: u64,
    cooldown_ms: u64,
    span_ms: u64,
}

impl CoalesceWindow {
    fn clamp_clock_rollback(&mut self, now_ms: u64) {
        self.until_ms = self.until_ms.min(now_ms.saturating_add(self.cooldown_ms));
    }
}

impl DirtyRouteState {
    fn new(dirty_revision: u64, dirty_order: u64, observed_at_ms: u64) -> Self {
        Self {
            dirty_revision,
            dirty_order,
            first_event_at_ms: observed_at_ms,
            last_event_at_ms: observed_at_ms,
            consecutive_retry_failures: 0,
            retry_not_before_ms: None,
            permanently_blocked: false,
            in_flight: None,
        }
    }

    fn clamp_clock_rollback(&mut self, now_ms: u64) {
        self.first_event_at_ms = self.first_event_at_ms.min(now_ms);
        self.last_event_at_ms = self.last_event_at_ms.min(now_ms);
        if let Some(retry_at) = self.retry_not_before_ms.as_mut() {
            let max_retry_at =
                now_ms.saturating_add(retry_delay_ms(self.consecutive_retry_failures));
            *retry_at = (*retry_at).min(max_retry_at);
        }
    }

    fn due_at_ms(&self, coalesce: CoalesceWindow) -> u64 {
        let debounce_due = self
            .last_event_at_ms
            .saturating_add(DEBOUNCE_MS)
            .min(self.first_event_at_ms.saturating_add(MAX_EVENT_LATENCY_MS));
        let coalesce_due = coalesce
            .until_ms
            .min(self.first_event_at_ms.saturating_add(coalesce.span_ms));
        self.retry_not_before_ms
            .unwrap_or(0)
            .max(coalesce_due)
            .max(debounce_due)
    }

    fn reset_retry(&mut self) {
        self.consecutive_retry_failures = 0;
        self.retry_not_before_ms = None;
    }
}

/// Daemon-owned dirty-route state with no route discovery or filesystem work.
#[derive(Debug, Default)]
pub(super) struct DirtySourceRoutes {
    // Watcher epochs are ledger-wide: once any event or explicit seed advances
    // the epoch, delayed events from older watcher instances are stale for
    // every route, including routes the ledger has not seen before.
    current_watcher_epoch: Option<u64>,
    // Seen and covered positions remain after a route becomes clean. Duplicate
    // or out-of-order delivery therefore cannot recreate acknowledged work,
    // while a completion can advance only the prefix it actually proved.
    seen_watermarks: BTreeMap<SourceRouteIdentity, EventWatermark>,
    covered_watermarks: BTreeMap<SourceRouteIdentity, EventWatermark>,
    // Bound repeat captures under steady appends without delaying an idle
    // route's first event. This is scheduling state only: restart reconstructs
    // dirty routes from committed generations as before.
    coalesce_until_ms: BTreeMap<SourceRouteIdentity, CoalesceWindow>,
    dirty: BTreeMap<SourceRouteIdentity, DirtyRouteState>,
    next_dirty_revision: u64,
    next_dirty_order: u64,
    next_admission_id: u64,
}

impl DirtySourceRoutes {
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.dirty.is_empty()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.dirty.len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn route_ids(&self) -> BTreeSet<SourceRouteIdentity> {
        self.dirty.keys().cloned().collect()
    }

    pub(super) fn retain_exact_routes(&mut self, routes: &BTreeSet<SourceRouteIdentity>) {
        self.seen_watermarks
            .retain(|route, _| routes.contains(route));
        self.covered_watermarks
            .retain(|route, _| routes.contains(route));
        self.coalesce_until_ms
            .retain(|route, _| routes.contains(route));
        self.dirty.retain(|route, _| routes.contains(route));
    }

    pub(super) fn seed_watermark(&self) -> EventWatermark {
        self.seen_watermarks
            .values()
            .copied()
            .max()
            .unwrap_or_else(|| EventWatermark::new(self.current_watcher_epoch.unwrap_or(0), 0))
    }

    /// Captures the watcher fence that a post-publication route observation
    /// may prove covered. The caller must sample the route after reading this
    /// value; reversing that order could clear an event delivered in between.
    #[allow(dead_code)] // Integration seam for the issue #281 coordinator branch.
    pub(super) fn seen_watermark(&self, route: &SourceRouteIdentity) -> Option<EventWatermark> {
        self.seen_watermarks.get(route).copied()
    }

    #[cfg(test)]
    fn covered_watermark(&self, route: &SourceRouteIdentity) -> Option<EventWatermark> {
        self.covered_watermarks.get(route).copied()
    }

    /// Records one exact-route watcher event if its watermark is strictly new.
    pub(super) fn record_event(
        &mut self,
        route: SourceRouteIdentity,
        watermark: EventWatermark,
        observed_at_ms: u64,
    ) -> bool {
        if self
            .current_watcher_epoch
            .is_some_and(|current| watermark.watcher_epoch < current)
        {
            return false;
        }
        self.current_watcher_epoch = Some(
            self.current_watcher_epoch
                .unwrap_or(watermark.watcher_epoch)
                .max(watermark.watcher_epoch),
        );
        if self
            .seen_watermarks
            .get(&route)
            .is_some_and(|current| watermark <= *current)
        {
            return false;
        }
        self.seen_watermarks.insert(route.clone(), watermark);
        self.mark_dirty(route, observed_at_ms);
        true
    }

    /// Marks only the provided exact routes dirty.
    ///
    /// The caller owns catalog, restart, overflow, and manual route selection;
    /// this ledger neither discovers routes nor derives identities. A seed is
    /// an explicit new dirty observation even when its supplied watermark was
    /// already seen, so it also reactivates a permanently blocked route.
    pub(super) fn seed_exact_routes<I>(
        &mut self,
        routes: I,
        watermark: EventWatermark,
        observed_at_ms: u64,
    ) where
        I: IntoIterator<Item = SourceRouteIdentity>,
    {
        self.current_watcher_epoch = Some(
            self.current_watcher_epoch
                .unwrap_or(watermark.watcher_epoch)
                .max(watermark.watcher_epoch),
        );
        for route in routes {
            self.seen_watermarks
                .entry(route.clone())
                .and_modify(|current| *current = (*current).max(watermark))
                .or_insert(watermark);
            self.mark_dirty(route.clone(), observed_at_ms);
            if let Some(state) = self.dirty.get_mut(&route) {
                state.reset_retry();
            }
            // Explicit demand still bypasses automatic coalescing.
            self.coalesce_until_ms.remove(&route);
        }
    }

    /// Schedules exact safety work only when no watcher/manual observation for
    /// that route is already pending or admitted.
    ///
    /// The caller owns the durable authority for selecting these routes. This
    /// ledger only prevents a safety projection from manufacturing a second
    /// observation while newer route work is already in flight.
    pub(super) fn seed_clean_exact_routes<I>(
        &mut self,
        routes: I,
        watermark: EventWatermark,
        observed_at_ms: u64,
    ) -> usize
    where
        I: IntoIterator<Item = SourceRouteIdentity>,
    {
        self.current_watcher_epoch = Some(
            self.current_watcher_epoch
                .unwrap_or(watermark.watcher_epoch)
                .max(watermark.watcher_epoch),
        );
        let mut scheduled = 0_usize;
        for route in routes {
            self.seen_watermarks
                .entry(route.clone())
                .and_modify(|current| *current = (*current).max(watermark))
                .or_insert(watermark);
            if self.dirty.contains_key(&route) {
                continue;
            }
            // A clean peer included by safety/configuration work has no
            // pending appends to coalesce. Preserve deadlines only for dirty
            // routes, whose eligibility the caller already checked.
            self.coalesce_until_ms.remove(&route);
            self.mark_dirty(route, observed_at_ms);
            scheduled = scheduled.saturating_add(1);
        }
        scheduled
    }

    /// Restores a durable non-retryable route disposition without inventing a
    /// scheduler deadline. A newer watcher event, explicit seed, or parser
    /// revision seed reactivates the route through `mark_dirty` as usual.
    pub(super) fn block_exact_routes<'a>(
        &mut self,
        routes: impl IntoIterator<Item = &'a SourceRouteIdentity>,
    ) {
        for route in routes {
            let Some(state) = self.dirty.get_mut(route) else {
                continue;
            };
            state.in_flight = None;
            state.permanently_blocked = true;
            state.reset_retry();
        }
    }

    fn clamp_route_clock_rollback(&mut self, route: &SourceRouteIdentity, now_ms: u64) {
        if let Some(state) = self.dirty.get_mut(route) {
            state.clamp_clock_rollback(now_ms);
        }
        if let Some(window) = self.coalesce_until_ms.get_mut(route) {
            window.clamp_clock_rollback(now_ms);
        }
    }

    fn clamp_clock_rollback(&mut self, now_ms: u64) {
        for state in self.dirty.values_mut() {
            state.clamp_clock_rollback(now_ms);
        }
        for window in self.coalesce_until_ms.values_mut() {
            window.clamp_clock_rollback(now_ms);
        }
    }

    fn coalesce_deadline(&self, route: &SourceRouteIdentity) -> CoalesceWindow {
        self.coalesce_until_ms
            .get(route)
            .copied()
            .unwrap_or_default()
    }

    /// Earliest time at which any non-blocked, non-admitted route can run.
    pub(super) fn next_due_at_ms(&self) -> Option<u64> {
        if self.dirty.is_empty() {
            return None;
        }
        self.dirty
            .iter()
            .filter(|(_, state)| !state.permanently_blocked && state.in_flight.is_none())
            .map(|(route, state)| state.due_at_ms(self.coalesce_deadline(route)))
            .min()
    }

    /// True when at least one non-blocked dirty route is awaiting retry after a
    /// previous refresh failure (including resource/source retry backoffs).
    pub(super) fn has_pending_retry_failures(&self) -> bool {
        self.dirty
            .values()
            .any(|state| !state.permanently_blocked && state.consecutive_retry_failures > 0)
    }

    /// Remaining delay until any non-blocked, non-admitted route can run,
    /// clamping persisted wall-clock deadlines if the system clock rolled back.
    pub(super) fn next_due_in_ms(&mut self, now_ms: u64) -> Option<u64> {
        self.clamp_clock_rollback(now_ms);
        self.next_due_at_ms().map(|due| due.saturating_sub(now_ms))
    }

    #[cfg(test)]
    pub(super) fn next_due_route(&mut self, now_ms: u64) -> Option<SourceRouteIdentity> {
        self.clamp_clock_rollback(now_ms);
        self.dirty
            .iter()
            .filter(|(route, state)| {
                !state.permanently_blocked
                    && state.in_flight.is_none()
                    && state.due_at_ms(self.coalesce_deadline(route)) <= now_ms
            })
            .min_by(|left, right| compare_dirty_route_priority(*left, *right))
            .map(|(route, _)| route.clone())
    }

    #[cfg(test)]
    pub(super) fn is_permanently_blocked(&self, route: &SourceRouteIdentity) -> bool {
        self.dirty
            .get(route)
            .is_some_and(|state| state.permanently_blocked)
    }

    /// Returns a deterministic bounded batch of routes that are ready now.
    ///
    /// The scheduler consumes the batch in one provider discovery/open/commit
    /// cycle. Sorting by the same dirty-age priority as single-route selection
    /// prevents a route's identity from starving older work at the batch cap;
    /// the bound prevents one wakeup from creating unbounded terminal metadata.
    pub(super) fn due_routes(
        &mut self,
        now_ms: u64,
        limit: usize,
    ) -> BTreeSet<SourceRouteIdentity> {
        self.clamp_clock_rollback(now_ms);
        let mut due = self
            .dirty
            .iter()
            .filter(|(route, state)| {
                !state.permanently_blocked
                    && state.in_flight.is_none()
                    && state.due_at_ms(self.coalesce_deadline(route)) <= now_ms
            })
            .collect::<Vec<_>>();
        due.sort_unstable_by(|left, right| compare_dirty_route_priority(*left, *right));
        due.into_iter()
            .take(limit)
            .map(|(route, _)| route.clone())
            .collect()
    }

    /// Full-catalog maintenance may include clean routes, but must not turn
    /// a peer's event into permission to retry blocked or deferred work.
    pub(super) fn all_routes_ready(&mut self, now_ms: u64) -> bool {
        self.clamp_clock_rollback(now_ms);
        self.dirty.iter().all(|(route, state)| {
            !state.permanently_blocked
                && state.in_flight.is_none()
                && state.due_at_ms(self.coalesce_deadline(route)) <= now_ms
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn elapse_retry_backoff_for_test(
        &mut self,
        route: &SourceRouteIdentity,
        now_ms: u64,
    ) -> Option<u64> {
        let state = self.dirty.get_mut(route)?;
        let remaining = state.retry_not_before_ms.take()?.saturating_sub(now_ms);
        Some(remaining)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn set_coalesce_cooldown_for_test(
        &mut self,
        route: SourceRouteIdentity,
        completed_at_ms: u64,
        refresh_duration_ms: u64,
    ) {
        let cooldown_ms = post_completion_coalesce_ms(refresh_duration_ms);
        self.coalesce_until_ms.insert(
            route,
            CoalesceWindow {
                until_ms: completed_at_ms.saturating_add(cooldown_ms),
                cooldown_ms,
                span_ms: refresh_duration_ms.saturating_add(cooldown_ms),
            },
        );
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn clear_coalesce_cooldown_for_test(&mut self, route: &SourceRouteIdentity) {
        self.coalesce_until_ms.remove(route);
    }

    /// Admits one eligible route, preferring the oldest dirty route first.
    #[cfg(test)]
    pub(super) fn admit_next(&mut self, now_ms: u64) -> Option<DirtySourceRouteAdmission> {
        if self.dirty.is_empty() {
            return None;
        }
        let route = self.next_due_route(now_ms)?;
        self.admit_exact(&route, now_ms)
    }

    pub(super) fn admit_exact(
        &mut self,
        route: &SourceRouteIdentity,
        now_ms: u64,
    ) -> Option<DirtySourceRouteAdmission> {
        self.clamp_route_clock_rollback(route, now_ms);
        let watermark = self.seen_watermarks.get(route).copied()?;
        let admission_id = self.allocate_admission_id();
        let coalesce_deadline = self.coalesce_deadline(route);
        let state = self.dirty.get_mut(route)?;
        if state.permanently_blocked
            || state.in_flight.is_some()
            || state.due_at_ms(coalesce_deadline) > now_ms
        {
            return None;
        }
        let dirty_revision = state.dirty_revision;
        state.in_flight = Some(InFlightAdmission {
            dirty_revision,
            admission_id,
        });
        Some(DirtySourceRouteAdmission {
            route: route.clone(),
            watermark,
            dirty_revision,
            admission_id,
            admitted_at_ms: now_ms,
        })
    }

    /// Atomically admits one bounded exact-route batch.
    pub(super) fn admit_exact_routes(
        &mut self,
        routes: &BTreeSet<SourceRouteIdentity>,
        now_ms: u64,
    ) -> Option<Vec<DirtySourceRouteAdmission>> {
        self.clamp_clock_rollback(now_ms);
        if routes.is_empty()
            || routes.iter().any(|route| {
                !self.seen_watermarks.contains_key(route)
                    || self.dirty.get(route).is_none_or(|state| {
                        state.permanently_blocked
                            || state.in_flight.is_some()
                            || state.due_at_ms(self.coalesce_deadline(route)) > now_ms
                    })
            })
        {
            return None;
        }
        let mut admissions = Vec::with_capacity(routes.len());
        for route in routes {
            admissions.push(self.admit_exact(route, now_ms)?);
        }
        Some(admissions)
    }

    /// Acknowledges the admitted watermark after publication or no-op proof.
    ///
    /// Returns true only when that exact admitted observation became clean. A
    /// newer event or seed remains dirty and a stale admission changes nothing.
    pub(super) fn acknowledge(
        &mut self,
        admission: &DirtySourceRouteAdmission,
        completed_at_ms: u64,
    ) -> bool {
        self.acknowledge_through(admission, admission.watermark, false, completed_at_ms)
    }

    /// Advances coverage through a successful generation-bound handoff.
    ///
    /// Unlike a plain admission acknowledgement, a matching route certificate
    /// may cover watcher events delivered while capture was running. An event
    /// delivered after the coordinator read the handoff fence has a greater
    /// watermark and remains dirty. Admission identity still fences stale or
    /// duplicate completions.
    pub(super) fn acknowledge_generation_coverage(
        &mut self,
        admission: &DirtySourceRouteAdmission,
        coverage: &VerifiedSourceRefreshRouteBoundary<'_>,
        completed_at_ms: u64,
    ) -> bool {
        if coverage.route() != &admission.route || coverage.covered_through() < admission.watermark
        {
            return false;
        }
        self.acknowledge_through(admission, coverage.covered_through(), true, completed_at_ms)
    }

    /// Records a retryable failure and returns its bounded backoff delay.
    ///
    /// Concurrent watcher events that arrive during a failed attempt (such as
    /// live SQLite writes triggering `SourceChanged`) remain dirty without
    /// resetting exponential backoff.
    pub(super) fn retryable_failure(
        &mut self,
        admission: &DirtySourceRouteAdmission,
        now_ms: u64,
    ) -> Option<u64> {
        self.record_retryable_failure(admission, now_ms)
    }

    /// New source bytes do not repair disk/memory pressure. Keep the ordinary
    /// retry deadline and failure count even when events arrive during capture.
    pub(super) fn resource_failure(
        &mut self,
        admission: &DirtySourceRouteAdmission,
        now_ms: u64,
    ) -> Option<u64> {
        self.record_retryable_failure(admission, now_ms)
    }

    pub(super) fn release_cancelled(&mut self, admission: &DirtySourceRouteAdmission) {
        if let Some(state) = self.dirty.get_mut(&admission.route) {
            if admission_matches(state, admission) {
                state.in_flight = None;
            }
        }
    }

    fn record_retryable_failure(
        &mut self,
        admission: &DirtySourceRouteAdmission,
        now_ms: u64,
    ) -> Option<u64> {
        let delay_ms = {
            let state = self.dirty.get_mut(&admission.route)?;
            if !admission_matches(state, admission) {
                return None;
            }
            state.in_flight = None;
            state.consecutive_retry_failures = state.consecutive_retry_failures.saturating_add(1);
            let delay_ms = retry_delay_ms(state.consecutive_retry_failures);
            state.retry_not_before_ms = Some(now_ms.saturating_add(delay_ms));
            delay_ms
        };
        self.clamp_route_clock_rollback(&admission.route, now_ms);
        Some(delay_ms)
    }

    /// Blocks the admitted observation until a newer event or explicit seed.
    ///
    /// If a trigger arrived during the admitted work, it is already a newer
    /// dirty observation and is deliberately not blocked by this stale result.
    pub(super) fn permanent_failure(&mut self, admission: &DirtySourceRouteAdmission) -> bool {
        let Some(state) = self.dirty.get_mut(&admission.route) else {
            return false;
        };
        if !admission_matches(state, admission) {
            return false;
        }
        state.in_flight = None;
        if state.dirty_revision != admission.dirty_revision {
            return false;
        }
        state.permanently_blocked = true;
        true
    }

    fn mark_dirty(&mut self, route: SourceRouteIdentity, observed_at_ms: u64) {
        let dirty_revision = self.allocate_dirty_revision();
        let needs_new_order = self
            .dirty
            .get(&route)
            .is_none_or(|state| state.permanently_blocked || state.in_flight.is_some());
        let new_order = needs_new_order.then(|| self.allocate_dirty_order());
        let Some(state) = self.dirty.get_mut(&route) else {
            self.dirty.insert(
                route.clone(),
                DirtyRouteState::new(dirty_revision, new_order.unwrap_or(0), observed_at_ms),
            );
            self.clamp_route_clock_rollback(&route, observed_at_ms);
            return;
        };

        let starts_work_after_admission = state
            .in_flight
            .as_ref()
            .is_some_and(|in_flight| state.dirty_revision == in_flight.dirty_revision);
        state.dirty_revision = dirty_revision;
        if state.permanently_blocked {
            state.dirty_order = new_order.unwrap_or(state.dirty_order);
            state.first_event_at_ms = observed_at_ms;
            state.last_event_at_ms = observed_at_ms;
            state.permanently_blocked = false;
            state.reset_retry();
        } else if starts_work_after_admission {
            state.dirty_order = new_order.unwrap_or(state.dirty_order);
            state.first_event_at_ms = observed_at_ms;
            state.last_event_at_ms = observed_at_ms;
            // Completion owns retry classification. A new source event can
            // repair a source failure, but cannot repair resource pressure.
        } else {
            state.last_event_at_ms = observed_at_ms;
        }
        self.clamp_route_clock_rollback(&route, observed_at_ms);
    }

    fn allocate_dirty_revision(&mut self) -> u64 {
        self.next_dirty_revision = self.next_dirty_revision.saturating_add(1);
        self.next_dirty_revision
    }

    fn allocate_dirty_order(&mut self) -> u64 {
        self.next_dirty_order = self.next_dirty_order.saturating_add(1);
        self.next_dirty_order
    }

    fn allocate_admission_id(&mut self) -> u64 {
        self.next_admission_id = self.next_admission_id.saturating_add(1);
        self.next_admission_id
    }

    fn acknowledge_through(
        &mut self,
        admission: &DirtySourceRouteAdmission,
        covered_through: EventWatermark,
        may_cover_newer_revision: bool,
        completed_at_ms: u64,
    ) -> bool {
        let Some(seen) = self.seen_watermarks.get(&admission.route).copied() else {
            return false;
        };
        if covered_through > seen {
            return false;
        }
        let should_remove = {
            let Some(state) = self.dirty.get_mut(&admission.route) else {
                return false;
            };
            if !admission_matches(state, admission) {
                return false;
            }
            state.in_flight = None;
            state.reset_retry();
            let current_covered = self
                .covered_watermarks
                .entry(admission.route.clone())
                .or_insert(covered_through);
            *current_covered = (*current_covered).max(covered_through);
            seen <= *current_covered
                && (may_cover_newer_revision || state.dirty_revision == admission.dirty_revision)
        };
        // Anchor post-completion coalescing to completion time and scale it by
        // refresh duration so slow captures keep a bounded duty cycle while
        // fast refreshes retain the normal 2s burst cadence.
        let refresh_duration_ms = completed_at_ms.saturating_sub(admission.admitted_at_ms);
        let cooldown_ms = post_completion_coalesce_ms(refresh_duration_ms);
        self.coalesce_until_ms.insert(
            admission.route.clone(),
            CoalesceWindow {
                until_ms: completed_at_ms.saturating_add(cooldown_ms),
                cooldown_ms,
                span_ms: refresh_duration_ms.saturating_add(cooldown_ms),
            },
        );
        if should_remove {
            self.dirty.remove(&admission.route);
        } else {
            self.clamp_route_clock_rollback(&admission.route, completed_at_ms);
        }
        should_remove
    }
}

fn compare_dirty_route_priority(
    (left_route, left_state): (&SourceRouteIdentity, &DirtyRouteState),
    (right_route, right_state): (&SourceRouteIdentity, &DirtyRouteState),
) -> Ordering {
    left_state
        .first_event_at_ms
        .cmp(&right_state.first_event_at_ms)
        .then_with(|| left_state.dirty_order.cmp(&right_state.dirty_order))
        .then_with(|| left_route.cmp(right_route))
}

fn admission_matches(state: &DirtyRouteState, admission: &DirtySourceRouteAdmission) -> bool {
    state.in_flight.as_ref().is_some_and(|in_flight| {
        in_flight.dirty_revision == admission.dirty_revision
            && in_flight.admission_id == admission.admission_id
    })
}

#[cfg(test)]
mod tests;

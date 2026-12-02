//! `scheduled` indexing mode: the daemon runs without a filesystem watcher and
//! submits the same request as `ctx import --all --incremental` on a timer.
//!
//! Deadlines track both monotonic [`Instant`] and wall-clock [`SystemTime`]:
//! - Wall-clock time advances across host sleep/suspend (where `Instant`
//!   pauses on macOS and Linux), so the daemon catches up immediately on wake
//!   instead of waiting out another full interval.
//! - Monotonic time is unaffected by backward wall-clock adjustments (such as
//!   NTP steps), so a clock step backward cannot stall scheduled refreshes.

use std::{
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use ctx_history_refresh::{RefreshRequest, RefreshSelection, SourceBackedReconciliationDemand};

use super::super::source_backed_refresh_coordinator::CoreRefreshEngine;

/// Retry delay when a tick finds other refresh work still queued.
const BUSY_RETRY: Duration = Duration::from_secs(60);

pub(super) struct ScheduledImport {
    configured_interval: Option<Duration>,
    last_tick: Instant,
    last_tick_wall: SystemTime,
    next_due: Instant,
    next_due_wall: SystemTime,
    /// The first refresh after a daemon started in `scheduled` mode
    /// authenticates existing history exhaustively, mirroring the startup
    /// boundary of `auto` mode. Daemons that started in `auto` mode already
    /// crossed that startup boundary and begin on the regular incremental
    /// cadence if reloaded into `scheduled` mode.
    startup_pending: bool,
    busy_retry_pending: bool,
}

impl ScheduledImport {
    pub(super) fn new(
        now: Instant,
        now_wall: SystemTime,
        initial_interval: Option<Duration>,
    ) -> Self {
        Self {
            configured_interval: initial_interval,
            last_tick: now,
            last_tick_wall: now_wall,
            next_due: now,
            next_due_wall: now_wall,
            startup_pending: initial_interval.is_some(),
            busy_retry_pending: false,
        }
    }

    /// Recomputes `next_due` immediately when the configured interval changes
    /// or when the daemon transitions between `auto` and `scheduled` modes.
    pub(super) fn reconcile_interval(
        &mut self,
        interval: Option<Duration>,
        now: Instant,
        now_wall: SystemTime,
    ) {
        if interval == self.configured_interval {
            return;
        }
        let previous = self.configured_interval;
        self.configured_interval = interval;
        match (previous, interval) {
            (_, None) => {
                self.busy_retry_pending = false;
            }
            (None, Some(new_interval)) => {
                self.busy_retry_pending = false;
                if self.startup_pending {
                    self.next_due = now;
                    self.next_due_wall = now_wall;
                } else {
                    self.last_tick = now;
                    self.last_tick_wall = now_wall;
                    self.next_due = now + new_interval;
                    self.next_due_wall = now_wall + new_interval;
                }
            }
            (Some(_), Some(new_interval)) => {
                if self.startup_pending {
                    self.next_due = now;
                    self.next_due_wall = now_wall;
                } else if self.busy_retry_pending {
                    let next_monotonic = self.last_tick + new_interval;
                    let next_wall = self.last_tick_wall + new_interval;
                    if next_monotonic > now && next_wall > now_wall {
                        // The lengthened interval puts the next tick in the
                        // future, so the deferred busy retry is no longer due.
                        self.busy_retry_pending = false;
                        self.next_due = next_monotonic;
                        self.next_due_wall = next_wall;
                    } else {
                        let retry = BUSY_RETRY.min(new_interval);
                        self.next_due = self.next_due.min(now + retry);
                        self.next_due_wall = self.next_due_wall.min(now_wall + retry);
                    }
                } else {
                    self.next_due = self.last_tick + new_interval;
                    self.next_due_wall = self.last_tick_wall + new_interval;
                }
            }
        }
    }

    fn is_due(&self, now: Instant, now_wall: SystemTime) -> bool {
        now >= self.next_due || now_wall >= self.next_due_wall
    }

    fn remaining_until_due(&self, now: Instant, now_wall: SystemTime) -> Duration {
        let remaining_monotonic = self.next_due.saturating_duration_since(now);
        let remaining_wall = self
            .next_due_wall
            .duration_since(now_wall)
            .unwrap_or(Duration::ZERO);
        remaining_monotonic.min(remaining_wall)
    }

    /// Submits one refresh of all history when the interval has elapsed and
    /// returns the submitted request id.
    pub(super) fn submit_if_due(
        &mut self,
        data_root: &Path,
        interval: Option<Duration>,
        engine: Option<&CoreRefreshEngine>,
        now: Instant,
        now_wall: SystemTime,
    ) -> Option<String> {
        self.reconcile_interval(interval, now, now_wall);
        let (Some(interval), Some(engine)) = (interval, engine) else {
            return None;
        };
        if !self.is_due(now, now_wall) {
            return None;
        }
        if engine.has_pending_request() {
            let retry = BUSY_RETRY.min(interval);
            self.next_due = now + retry;
            self.next_due_wall = now_wall + retry;
            self.busy_retry_pending = true;
            return None;
        }
        let demand = if self.startup_pending {
            SourceBackedReconciliationDemand::Exhaustive
        } else {
            SourceBackedReconciliationDemand::Incremental
        };
        let request_id = uuid::Uuid::now_v7().to_string();
        let request =
            RefreshRequest::selected_import(request_id.clone(), RefreshSelection::All, demand);
        match engine.submit(data_root, request) {
            Ok(admission) => {
                let (_status, barrier) = admission.into_parts();
                // An unreleased barrier would keep the request unclaimable.
                if let Some(barrier) = barrier {
                    barrier.release(engine);
                }
                self.startup_pending = false;
                self.busy_retry_pending = false;
                self.last_tick = now;
                self.last_tick_wall = now_wall;
                self.next_due = now + interval;
                self.next_due_wall = now_wall + interval;
                Some(request_id)
            }
            Err(_) => {
                let retry = BUSY_RETRY.min(interval);
                self.next_due = now + retry;
                self.next_due_wall = now_wall + retry;
                self.busy_retry_pending = true;
                None
            }
        }
    }

    /// Remaining wait until the next scheduled tick, if scheduled mode is active.
    pub(super) fn next_wait(
        &mut self,
        interval: Option<Duration>,
        now: Instant,
        now_wall: SystemTime,
    ) -> Option<Duration> {
        self.reconcile_interval(interval, now, now_wall);
        interval.map(|_| self.remaining_until_due(now, now_wall))
    }

    /// Bounds the daemon's idle wait so the next tick is not missed.
    #[cfg(test)]
    pub(super) fn bound_wait(
        &mut self,
        wait_for: Duration,
        interval: Option<Duration>,
        now: Instant,
        now_wall: SystemTime,
    ) -> Duration {
        self.next_wait(interval, now, now_wall)
            .map_or(wait_for, |remaining| wait_for.min(remaining))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(10 * 60);

    fn engine() -> CoreRefreshEngine {
        crate::source_backed_refresh_adapter::refresh_engine(&crate::test_support::CONFIG)
    }

    fn demand(engine: &CoreRefreshEngine, request_id: &str) -> String {
        engine
            .status_for_test(request_id)
            .and_then(|status| status["reconciliation_demand"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    #[test]
    fn other_modes_never_submit_or_bound_the_wait() {
        let temp = tempfile::tempdir().unwrap();
        let engine = engine();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut schedule = ScheduledImport::new(now, now_wall, None);

        assert_eq!(
            schedule.submit_if_due(temp.path(), None, Some(&engine), now, now_wall),
            None
        );
        assert!(!engine.has_pending_request());
        let idle = Duration::from_secs(900);
        assert_eq!(schedule.bound_wait(idle, None, now, now_wall), idle);
    }

    #[test]
    fn first_refresh_is_exhaustive_then_waits_for_the_interval() {
        let temp = tempfile::tempdir().unwrap();
        let engine = engine();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut schedule = ScheduledImport::new(now, now_wall, Some(INTERVAL));

        let first = schedule
            .submit_if_due(temp.path(), Some(INTERVAL), Some(&engine), now, now_wall)
            .expect("the startup refresh is due immediately");
        assert!(engine.has_pending_request());
        assert_eq!(demand(&engine, &first), "exhaustive");
        assert_eq!(
            schedule.bound_wait(Duration::from_secs(3600), Some(INTERVAL), now, now_wall),
            INTERVAL
        );
        assert_eq!(
            schedule.submit_if_due(temp.path(), Some(INTERVAL), Some(&engine), now, now_wall),
            None,
            "nothing is due before the interval elapses"
        );
    }

    #[test]
    fn queued_work_defers_the_tick_instead_of_stacking_requests() {
        let temp = tempfile::tempdir().unwrap();
        let engine = engine();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut schedule = ScheduledImport::new(now, now_wall, Some(INTERVAL));
        schedule
            .submit_if_due(temp.path(), Some(INTERVAL), Some(&engine), now, now_wall)
            .unwrap();

        let later = now + INTERVAL;
        let later_wall = now_wall + INTERVAL;
        assert_eq!(
            schedule.submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&engine),
                later,
                later_wall
            ),
            None
        );
        assert_eq!(
            schedule.bound_wait(Duration::from_secs(3600), Some(INTERVAL), later, later_wall),
            BUSY_RETRY
        );
    }

    #[test]
    fn later_refreshes_are_incremental() {
        let temp = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut schedule = ScheduledImport::new(now, now_wall, Some(INTERVAL));
        schedule.startup_pending = false;
        let engine = engine();

        let request = schedule
            .submit_if_due(temp.path(), Some(INTERVAL), Some(&engine), now, now_wall)
            .unwrap();
        assert_eq!(demand(&engine, &request), "incremental");
    }

    #[test]
    fn interval_change_recomputes_next_due_immediately() {
        let temp = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let day = Duration::from_secs(1440 * 60);
        let mut schedule = ScheduledImport::new(now, now_wall, Some(day));
        let startup_engine = engine();
        schedule
            .submit_if_due(temp.path(), Some(day), Some(&startup_engine), now, now_wall)
            .expect("initial startup refresh");

        // Shorten from 1440m to 5m after 1 minute: remaining wait shrinks to 4m immediately.
        let one_minute = Duration::from_secs(60);
        let five_minutes = Duration::from_secs(5 * 60);
        assert_eq!(
            schedule.bound_wait(
                Duration::from_secs(3600),
                Some(five_minutes),
                now + one_minute,
                now_wall + one_minute,
            ),
            Duration::from_secs(4 * 60)
        );

        // Shorten further to 1m after 2 minutes: already overdue, submits immediately.
        let two_minutes = Duration::from_secs(2 * 60);
        let one_minute_interval = Duration::from_secs(60);
        let fresh_engine = engine();
        let request = schedule
            .submit_if_due(
                temp.path(),
                Some(one_minute_interval),
                Some(&fresh_engine),
                now + two_minutes,
                now_wall + two_minutes,
            )
            .expect("shortening below elapsed time must make refresh due immediately");
        assert_eq!(demand(&fresh_engine, &request), "incremental");

        // Lengthening from 1m to 30m extends next_due from last_tick immediately.
        let thirty_minutes = Duration::from_secs(30 * 60);
        assert_eq!(
            schedule.bound_wait(
                Duration::from_secs(3600),
                Some(thirty_minutes),
                now + two_minutes,
                now_wall + two_minutes,
            ),
            thirty_minutes
        );
    }

    #[test]
    fn reload_from_auto_to_scheduled_waits_for_interval_without_duplicate_exhaustive_startup() {
        let temp = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut schedule = ScheduledImport::new(now, now_wall, None);
        let fresh_engine = engine();

        assert_eq!(
            schedule.submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&fresh_engine),
                now,
                now_wall
            ),
            None,
            "transitioning from auto must not submit a duplicate exhaustive startup refresh"
        );
        assert_eq!(
            schedule.bound_wait(Duration::from_secs(3600), Some(INTERVAL), now, now_wall),
            INTERVAL
        );

        let request = schedule
            .submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&fresh_engine),
                now + INTERVAL,
                now_wall + INTERVAL,
            )
            .expect("scheduled incremental refresh must fire after the interval");
        assert_eq!(demand(&fresh_engine, &request), "incremental");
    }

    #[test]
    fn wall_clock_advance_across_sleep_triggers_immediate_catch_up_and_backward_step_uses_monotonic(
    ) {
        let temp = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut schedule = ScheduledImport::new(now, now_wall, Some(INTERVAL));
        let startup_engine = engine();
        schedule
            .submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&startup_engine),
                now,
                now_wall,
            )
            .unwrap();

        // Simulate host sleep: monotonic Instant barely moved, wall clock jumped by 2 hours.
        let after_sleep_wall = now_wall + Duration::from_secs(2 * 3600);
        assert_eq!(
            schedule.bound_wait(
                Duration::from_secs(3600),
                Some(INTERVAL),
                now + Duration::from_secs(1),
                after_sleep_wall,
            ),
            Duration::ZERO
        );
        let sleep_engine = engine();
        let caught_up = schedule
            .submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&sleep_engine),
                now + Duration::from_secs(1),
                after_sleep_wall,
            )
            .expect("wall-clock advance across sleep must trigger catch-up immediately");
        assert_eq!(demand(&sleep_engine, &caught_up), "incremental");

        // Simulate backward wall-clock jump (NTP step back 1 hour): monotonic Instant still fires.
        let after_ntp_monotonic = now + Duration::from_secs(1) + INTERVAL;
        let backward_wall = after_sleep_wall - Duration::from_secs(3600);
        let ntp_engine = engine();
        assert_eq!(
            schedule.bound_wait(
                Duration::from_secs(3600),
                Some(INTERVAL),
                after_ntp_monotonic,
                backward_wall,
            ),
            Duration::ZERO
        );
        let ntp_refresh = schedule
            .submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&ntp_engine),
                after_ntp_monotonic,
                backward_wall,
            )
            .expect("backward wall-clock step must not delay monotonic schedule");
        assert_eq!(demand(&ntp_engine, &ntp_refresh), "incremental");
    }

    #[test]
    fn lengthening_interval_while_busy_retry_pending_recomputes_next_due() {
        let temp = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let now_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let busy_engine = engine();
        let mut schedule = ScheduledImport::new(now, now_wall, Some(INTERVAL));
        schedule
            .submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&busy_engine),
                now,
                now_wall,
            )
            .expect("initial startup refresh");

        // At t = 10m the engine still has a pending request, setting busy_retry_pending = true.
        let at_due = now + INTERVAL;
        let at_due_wall = now_wall + INTERVAL;
        assert_eq!(
            schedule.submit_if_due(
                temp.path(),
                Some(INTERVAL),
                Some(&busy_engine),
                at_due,
                at_due_wall,
            ),
            None
        );
        assert_eq!(
            schedule.bound_wait(
                Duration::from_secs(3600),
                Some(INTERVAL),
                at_due,
                at_due_wall
            ),
            BUSY_RETRY
        );

        // Ten seconds later the user lengthens the interval to 1440m: the 60s
        // busy retry must be cleared and next_due recomputed to last_tick + 1440m.
        let day = Duration::from_secs(1440 * 60);
        let at_change = at_due + Duration::from_secs(10);
        let at_change_wall = at_due_wall + Duration::from_secs(10);
        let idle_engine = engine();
        assert_eq!(
            schedule.submit_if_due(
                temp.path(),
                Some(day),
                Some(&idle_engine),
                at_change,
                at_change_wall,
            ),
            None
        );
        assert_eq!(
            schedule.bound_wait(day, Some(day), at_change, at_change_wall),
            day - (INTERVAL + Duration::from_secs(10))
        );
        // Even past the old 60s retry window, nothing fires before 1440m.
        let past_old_retry = at_due + BUSY_RETRY + Duration::from_secs(5);
        let past_old_retry_wall = at_due_wall + BUSY_RETRY + Duration::from_secs(5);
        assert_eq!(
            schedule.submit_if_due(
                temp.path(),
                Some(day),
                Some(&idle_engine),
                past_old_retry,
                past_old_retry_wall,
            ),
            None
        );
    }
}

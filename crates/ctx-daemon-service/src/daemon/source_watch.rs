use std::{
    sync::Arc,
    time::{Duration as StdDuration, Instant},
};

use super::super::{
    daemon_wakeup::{DaemonWake, DaemonWakeup, SourceWatchBatch},
    source_backed_refresh_coordinator::CoreRefreshEngine,
};
use super::{watch_runtime::WatchCatalogReconcileTrigger, DaemonRuntime};

/// Scheduler callers borrow the stable owner retained outside the daemon loop;
/// selecting an active refresh engine must not clone its `Arc` per cycle.
pub(super) fn daemon_scheduler_source_refresh(
    source_refresh_coordinator: &Option<Arc<CoreRefreshEngine>>,
) -> Option<&CoreRefreshEngine> {
    source_refresh_coordinator.as_deref()
}

pub(super) fn install_source_watch_ingress(
    wakeup: &DaemonWakeup,
    source_refresh: Option<&Arc<CoreRefreshEngine>>,
) {
    if wakeup.has_source_watch_sink() {
        return;
    }
    let Some(source_refresh) = source_refresh.cloned() else {
        return;
    };
    let pressure_refresh = Arc::clone(&source_refresh);
    wakeup.install_source_watch_pressure_sink(Arc::new(move |watermark| {
        pressure_refresh.fence_watch_uncertainty(watermark);
    }));
    wakeup.install_source_watch_sink(Arc::new(move |batch: &SourceWatchBatch| {
        if let Some(watermark) = batch.reconcile {
            source_refresh.fence_watch_uncertainty(watermark);
            return;
        }
        let observed_at_ms = source_route_ledger_now_ms();
        source_refresh.record_watch_routes_with_members(
            batch
                .routes
                .iter()
                .map(|(route, watermark)| (route.clone(), *watermark)),
            batch.members.clone(),
            observed_at_ms,
        );
    }));
}

pub(super) fn source_route_ledger_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DaemonWaitReason {
    SafetyReconcile,
    RetryBackoff,
    ScheduledRefresh,
    ScheduledImportDeferral,
    SharingDiscovery,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DaemonWaitPlan {
    pub(super) duration: StdDuration,
    pub(super) reason: DaemonWaitReason,
}

impl DaemonWaitPlan {
    pub(super) fn with_scheduled_import_wait(
        self,
        scheduled_wait: Option<StdDuration>,
        did_work: bool,
    ) -> Self {
        let Some(scheduled_wait) = scheduled_wait else {
            return self;
        };
        let (duration, reason) = if !did_work && scheduled_wait.is_zero() {
            // An overdue scheduled tick that was not admitted during an idle
            // cycle (for example, when no refresh service is active) must not
            // spin at zero delay, and must not count as a failure retry.
            (
                super::super::daemon_retry::DaemonRetryBackoff::BASE_DELAY,
                DaemonWaitReason::ScheduledImportDeferral,
            )
        } else {
            (scheduled_wait, DaemonWaitReason::ScheduledRefresh)
        };
        if duration < self.duration {
            Self { duration, reason }
        } else {
            self
        }
    }

    pub(super) fn with_sharing_wait(self, sharing_wait: StdDuration) -> Self {
        if sharing_wait < self.duration {
            Self {
                duration: sharing_wait,
                reason: DaemonWaitReason::SharingDiscovery,
            }
        } else {
            self
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct DaemonTimeoutClassification {
    pub(super) retry_due: bool,
    pub(super) daemon_refresh_due: bool,
    pub(super) scheduled_refresh_due: bool,
}

pub(super) fn classify_daemon_timeout_wakeup(
    timed_out: bool,
    reason: DaemonWaitReason,
    retry_due: bool,
    scheduled_refresh_due: bool,
    safety_due: bool,
) -> DaemonTimeoutClassification {
    if !timed_out {
        return DaemonTimeoutClassification::default();
    }
    let retry_due = retry_due || reason == DaemonWaitReason::RetryBackoff;
    let daemon_refresh_due =
        !retry_due && (scheduled_refresh_due || reason == DaemonWaitReason::ScheduledRefresh);
    let scheduled_refresh_due = !retry_due
        && (daemon_refresh_due
            || safety_due
            || matches!(
                reason,
                DaemonWaitReason::SafetyReconcile
                    | DaemonWaitReason::ScheduledImportDeferral
                    | DaemonWaitReason::SharingDiscovery
            ));
    DaemonTimeoutClassification {
        retry_due,
        daemon_refresh_due,
        scheduled_refresh_due,
    }
}

pub(super) fn watch_reconcile_trigger_for_wake(
    wake: &DaemonWake,
) -> Option<WatchCatalogReconcileTrigger> {
    wake.source_watch
        .reconcile
        .map(WatchCatalogReconcileTrigger::CatalogControl)
        .or_else(|| {
            wake.source_watch
                .rearm
                .then_some(WatchCatalogReconcileTrigger::WatcherRecovery)
        })
        .or_else(|| {
            wake.filesystem
                .then_some(WatchCatalogReconcileTrigger::Filesystem)
        })
}

pub(super) fn update_daemon_failure_state(
    failed: bool,
    iteration: &super::DaemonIteration,
    shutdown_requested: bool,
) -> bool {
    let iteration_failed =
        iteration.failed && !(shutdown_requested && iteration.cancelled_by_shutdown);
    (failed && !iteration.core_refresh_succeeded) || iteration_failed
}

pub(super) fn should_write_active_watch_receipt(
    wake: &DaemonWake,
    safety_due: bool,
    source_retry_due: bool,
    timeout_class: DaemonTimeoutClassification,
    watcher_degraded: bool,
) -> bool {
    if watcher_degraded {
        return false;
    }
    let source_watch_activity = wake.filesystem
        || wake.source_watch.reconcile.is_some()
        || wake.source_watch.rearm
        || !wake.source_watch.routes.is_empty();
    safety_due || source_watch_activity || source_retry_due || timeout_class.daemon_refresh_due
}

pub(super) fn daemon_wait_plan(
    runtime: &DaemonRuntime,
    source_refresh: Option<&CoreRefreshEngine>,
    next_safety_reconcile: Instant,
    now: Instant,
    did_work: bool,
) -> DaemonWaitPlan {
    let plan = daemon_next_work_wait_plan(runtime, source_refresh, next_safety_reconcile, now);
    if !did_work && plan.duration.is_zero() {
        // An overdue deadline is not proof that work can be admitted. After a
        // no-progress cycle, bound timeout retries while still letting real
        // filesystem/IPC signals wake the daemon immediately. A due safety
        // reconciliation retains its own deadline and advances it on wake.
        let safety_wait = next_safety_reconcile.saturating_duration_since(now);
        let base_delay = super::super::daemon_retry::DaemonRetryBackoff::BASE_DELAY;
        return if safety_wait <= base_delay {
            DaemonWaitPlan {
                duration: safety_wait,
                reason: DaemonWaitReason::SafetyReconcile,
            }
        } else {
            let reason = match plan.reason {
                DaemonWaitReason::ScheduledRefresh | DaemonWaitReason::ScheduledImportDeferral => {
                    DaemonWaitReason::ScheduledImportDeferral
                }
                _ => DaemonWaitReason::RetryBackoff,
            };
            DaemonWaitPlan {
                duration: base_delay,
                reason,
            }
        };
    }
    plan
}

#[cfg(test)]
pub(crate) fn daemon_wait_duration(
    runtime: &DaemonRuntime,
    source_refresh: Option<&CoreRefreshEngine>,
    next_safety_reconcile: Instant,
    now: Instant,
    did_work: bool,
) -> StdDuration {
    daemon_wait_plan(
        runtime,
        source_refresh,
        next_safety_reconcile,
        now,
        did_work,
    )
    .duration
}

fn daemon_next_work_wait_plan(
    runtime: &DaemonRuntime,
    source_refresh: Option<&CoreRefreshEngine>,
    next_safety_reconcile: Instant,
    now: Instant,
) -> DaemonWaitPlan {
    let pending_source_refresh = source_refresh.is_some_and(CoreRefreshEngine::has_pending_request);
    let mut plan = DaemonWaitPlan {
        duration: next_safety_reconcile.saturating_duration_since(now),
        reason: DaemonWaitReason::SafetyReconcile,
    };
    let mut prefer = |candidate: StdDuration, reason: DaemonWaitReason| {
        if candidate < plan.duration {
            plan = DaemonWaitPlan {
                duration: candidate,
                reason,
            };
        }
    };
    if pending_source_refresh {
        if runtime.history_retry.ready()
            && source_refresh.is_none_or(|refresh| !refresh.watch_uncertainty_pending())
        {
            return DaemonWaitPlan {
                duration: StdDuration::ZERO,
                reason: DaemonWaitReason::ScheduledRefresh,
            };
        }
        // A retained Core request owns the scheduler while its control-plane
        // retry is backed off. The scheduler returns before dirty routes and
        // every optional consumer/sidecar, so only the owning retry deadline
        // can usefully wake it in this state.
        if let Some(retry_after_ms) = runtime.history_retry.retry_after_ms() {
            prefer(
                StdDuration::from_millis(retry_after_ms),
                DaemonWaitReason::RetryBackoff,
            );
        }
        return plan;
    }
    if let Some(remaining) = runtime.consumer_retry_deferral.remaining(now) {
        prefer(remaining, DaemonWaitReason::RetryBackoff);
    } else {
        for retry_after_ms in [
            runtime.history_retry.retry_after_ms(),
            runtime.semantic_retry.retry_after_ms(),
            runtime.semantic_activation_retry.retry_after_ms(),
        ]
        .into_iter()
        .flatten()
        {
            prefer(
                StdDuration::from_millis(retry_after_ms),
                DaemonWaitReason::RetryBackoff,
            );
        }
    }
    if let Some(route_due_ms) = source_refresh
        .and_then(|refresh| refresh.next_dirty_route_due_in_ms(source_route_ledger_now_ms()))
    {
        prefer(
            StdDuration::from_millis(route_due_ms),
            DaemonWaitReason::ScheduledRefresh,
        );
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_plan_and_timeout_classification_cover_all_scheduled_reasons() {
        let now = Instant::now();
        let runtime = DaemonRuntime::default();
        let safety_plan =
            daemon_wait_plan(&runtime, None, now + StdDuration::from_secs(300), now, true);
        assert_eq!(safety_plan.reason, DaemonWaitReason::SafetyReconcile);
        assert_eq!(
            classify_daemon_timeout_wakeup(true, safety_plan.reason, false, false, true),
            DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: false,
                scheduled_refresh_due: true,
            }
        );

        let sharing_plan = safety_plan.with_sharing_wait(StdDuration::from_secs(30));
        assert_eq!(sharing_plan.reason, DaemonWaitReason::SharingDiscovery);
        assert_eq!(sharing_plan.duration, StdDuration::from_secs(30));
        assert_eq!(
            classify_daemon_timeout_wakeup(true, sharing_plan.reason, false, false, false),
            DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: false,
                scheduled_refresh_due: true,
            }
        );

        assert_eq!(
            classify_daemon_timeout_wakeup(
                true,
                DaemonWaitReason::ScheduledRefresh,
                false,
                false,
                false
            ),
            DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: true,
                scheduled_refresh_due: true,
            }
        );

        assert_eq!(
            classify_daemon_timeout_wakeup(
                true,
                DaemonWaitReason::RetryBackoff,
                false,
                false,
                false
            ),
            DaemonTimeoutClassification {
                retry_due: true,
                daemon_refresh_due: false,
                scheduled_refresh_due: false,
            }
        );

        assert_eq!(
            classify_daemon_timeout_wakeup(
                false,
                DaemonWaitReason::SharingDiscovery,
                true,
                true,
                true
            ),
            DaemonTimeoutClassification::default()
        );
    }

    #[test]
    fn scheduled_import_wait_classifies_shorter_tick_and_clamps_idle_zero_wait() {
        let retry_plan = DaemonWaitPlan {
            duration: StdDuration::from_secs(120),
            reason: DaemonWaitReason::RetryBackoff,
        };
        let scheduled_wins =
            retry_plan.with_scheduled_import_wait(Some(StdDuration::from_secs(60)), false);
        assert_eq!(scheduled_wins.duration, StdDuration::from_secs(60));
        assert_eq!(scheduled_wins.reason, DaemonWaitReason::ScheduledRefresh);
        assert_eq!(
            classify_daemon_timeout_wakeup(true, scheduled_wins.reason, false, false, false),
            DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: true,
                scheduled_refresh_due: true,
            }
        );

        let sharing_wins = scheduled_wins.with_sharing_wait(StdDuration::from_secs(30));
        assert_eq!(sharing_wins.duration, StdDuration::from_secs(30));
        assert_eq!(sharing_wins.reason, DaemonWaitReason::SharingDiscovery);

        let retry_wins =
            retry_plan.with_scheduled_import_wait(Some(StdDuration::from_secs(300)), false);
        assert_eq!(retry_wins, retry_plan);
        assert_eq!(
            retry_plan.with_scheduled_import_wait(None, false),
            retry_plan
        );

        let idle_zero_clamped =
            retry_plan.with_scheduled_import_wait(Some(StdDuration::ZERO), false);
        assert_eq!(
            idle_zero_clamped,
            DaemonWaitPlan {
                duration: super::super::super::daemon_retry::DaemonRetryBackoff::BASE_DELAY,
                reason: DaemonWaitReason::ScheduledImportDeferral,
            }
        );
        assert_eq!(
            classify_daemon_timeout_wakeup(true, idle_zero_clamped.reason, false, false, false),
            DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: false,
                scheduled_refresh_due: true,
            }
        );

        let short_safety = DaemonWaitPlan {
            duration: StdDuration::from_secs(5),
            reason: DaemonWaitReason::SafetyReconcile,
        };
        assert_eq!(
            short_safety.with_scheduled_import_wait(Some(StdDuration::ZERO), false),
            short_safety
        );

        let active_zero = retry_plan.with_scheduled_import_wait(Some(StdDuration::ZERO), true);
        assert_eq!(
            active_zero,
            DaemonWaitPlan {
                duration: StdDuration::ZERO,
                reason: DaemonWaitReason::ScheduledRefresh,
            }
        );
    }

    #[test]
    fn idle_zero_delay_scheduled_refresh_in_auto_mode_does_not_record_retry_backoff() {
        let now = Instant::now();
        let runtime = DaemonRuntime::default();
        let coordinator = CoreRefreshEngine::new();
        let route = ctx_history_index::SourceRouteIdentity::from_sha256("a".repeat(64)).unwrap();
        coordinator
            .initialize_watch_route_authority(std::collections::BTreeSet::from([route.clone()]));
        coordinator
            .record_watch_routes([(route, ctx_history_refresh::EventWatermark::new(1, 1))], 0);

        // An overdue dirty route in `auto` mode produces a zero-delay ScheduledRefresh
        // plan. When the cycle made no progress (`!did_work`), clamping must preserve a
        // non-retry deferral reason so healthy daemons never increment retry telemetry.
        let plan = daemon_wait_plan(
            &runtime,
            Some(&coordinator),
            now + StdDuration::from_secs(300),
            now,
            false,
        );
        assert_eq!(
            plan,
            DaemonWaitPlan {
                duration: super::super::super::daemon_retry::DaemonRetryBackoff::BASE_DELAY,
                reason: DaemonWaitReason::ScheduledImportDeferral,
            }
        );
        assert_eq!(
            classify_daemon_timeout_wakeup(true, plan.reason, false, false, false),
            DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: false,
                scheduled_refresh_due: true,
            }
        );

        // An actual overdue retry backoff still stays RetryBackoff when idle.
        let mut retry_runtime = DaemonRuntime::default();
        retry_runtime.history_retry.consecutive_failures = 1;
        retry_runtime.history_retry.retry_not_before = Some(now);
        retry_runtime.history_retry.retry_not_before_at_ms = Some(0);
        let retry_plan = daemon_wait_plan(
            &retry_runtime,
            None,
            now + StdDuration::from_secs(300),
            now,
            false,
        );
        assert_eq!(
            retry_plan,
            DaemonWaitPlan {
                duration: super::super::super::daemon_retry::DaemonRetryBackoff::BASE_DELAY,
                reason: DaemonWaitReason::RetryBackoff,
            }
        );
        assert!(
            classify_daemon_timeout_wakeup(true, retry_plan.reason, false, false, false).retry_due
        );
    }

    #[test]
    fn active_watch_receipt_skips_control_and_sharing_wakeups() {
        let idle_wake = DaemonWake::default();
        assert!(!should_write_active_watch_receipt(
            &idle_wake,
            false,
            false,
            DaemonTimeoutClassification::default(),
            false,
        ));
        let sharing_timeout = classify_daemon_timeout_wakeup(
            true,
            DaemonWaitReason::SharingDiscovery,
            false,
            false,
            false,
        );
        assert!(!should_write_active_watch_receipt(
            &idle_wake,
            false,
            false,
            sharing_timeout,
            false,
        ));
        let fs_wake = DaemonWake {
            filesystem: true,
            ..DaemonWake::default()
        };
        assert!(should_write_active_watch_receipt(
            &fs_wake,
            false,
            false,
            DaemonTimeoutClassification::default(),
            false,
        ));
        assert!(!should_write_active_watch_receipt(
            &fs_wake,
            true,
            true,
            DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: true,
                scheduled_refresh_due: true,
            },
            true,
        ));
        let refresh_timeout = classify_daemon_timeout_wakeup(
            true,
            DaemonWaitReason::ScheduledRefresh,
            false,
            false,
            false,
        );
        assert!(should_write_active_watch_receipt(
            &idle_wake,
            false,
            false,
            refresh_timeout,
            false,
        ));
        assert!(!should_write_active_watch_receipt(
            &idle_wake,
            false,
            false,
            refresh_timeout,
            true,
        ));
    }

    #[test]
    fn failure_state_clears_only_after_core_refresh_recovers() {
        let idle = super::super::DaemonIteration::new(
            false,
            false,
            super::super::DaemonCycleStateV1::unknown(),
        );
        let failed = super::super::DaemonIteration::new(
            false,
            true,
            super::super::DaemonCycleStateV1::unknown(),
        );
        let mut recovered = super::super::DaemonIteration::new(
            false,
            false,
            super::super::DaemonCycleStateV1::unknown(),
        );
        recovered.core_refresh_succeeded = true;

        let mut state = false;
        state = update_daemon_failure_state(state, &idle, false);
        assert!(!state);
        state = update_daemon_failure_state(state, &failed, false);
        assert!(state);
        state = update_daemon_failure_state(state, &idle, false);
        assert!(state, "idle cycles must not clear an unrecovered failure");
        state = update_daemon_failure_state(state, &recovered, false);
        assert!(
            !state,
            "a completed Core refresh must clear a prior transient failure"
        );

        let mut shutdown_cancelled = super::super::DaemonIteration::new(
            false,
            true,
            super::super::DaemonCycleStateV1::unknown(),
        );
        shutdown_cancelled.cancelled_by_shutdown = true;
        assert!(
            !update_daemon_failure_state(false, &shutdown_cancelled, true),
            "cooperative shutdown cancellation must not mark a clean daemon stop failed"
        );
        assert!(
            update_daemon_failure_state(true, &shutdown_cancelled, true),
            "cooperative shutdown cancellation must not erase a prior real failure"
        );
        assert!(
            update_daemon_failure_state(false, &shutdown_cancelled, false),
            "shutdown-cancelled marker without shutdown request must remain a failure"
        );
        assert!(
            update_daemon_failure_state(false, &failed, true),
            "a real refresh failure right before shutdown must still mark the daemon failed"
        );
    }
}

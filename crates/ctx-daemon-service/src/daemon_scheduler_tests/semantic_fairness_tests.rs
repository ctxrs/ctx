use std::time::Instant;

use super::*;
use crate::daemon_scheduler::semantic_fairness::{
    SEMANTIC_FAIR_TURN_MAX_BOUNDARIES, SEMANTIC_FAIR_TURN_MAX_DURATION,
};
use crate::daemon_scheduler::source_route_ledger_now_ms;

#[test]
fn long_semantic_reembed_yields_to_queued_core_after_fair_turn_and_resumes() {
    let temp = tempfile::tempdir().unwrap();
    let coordinator = CoreRefreshEngine::with_executor(Arc::new(
        |execution: SourceBackedRefreshExecution<'_>| {
            Ok(publish_empty_authoritative_generation(&execution))
        },
    ));
    coordinator.enqueue_for_test(None);
    let mut runtime = DaemonRuntime::default();

    let first_core = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    assert!(first_core.did_work);
    let first_generation = pinned_generation(temp.path());

    // Queue a Core successor while a long semantic pass stays budget_exhausted.
    coordinator.enqueue_for_test(Some(first_generation.clone()));
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

    // Semantic gets its bounded fair turn (SEMANTIC_FAIR_TURN_MAX_BOUNDARIES),
    // then yields so the queued Core request is never starved.
    for boundary in 1..=SEMANTIC_FAIR_TURN_MAX_BOUNDARIES {
        let _jobs = install_jobs(
            calls.clone(),
            Some(json!({
                "status": "budget_exhausted",
                "semantic_progress_sequence": boundary as u64,
                "source_records_decoded": 1,
                "source_generation_ready": false,
                "source_work_remaining": true,
                "sources_completed": boundary as u64,
                "sources_total": 100,
            })),
        );
        let iteration = run_daemon_scheduler_cycle_with_activity(
            &daemon_args(),
            temp.path(),
            &mut runtime,
            None,
            true,
            None,
            Some(&coordinator),
        )
        .unwrap();
        assert!(iteration.continue_immediately);
        assert!(
            coordinator.has_pending_request(),
            "Core must wait during semantic boundary {boundary}/{SEMANTIC_FAIR_TURN_MAX_BOUNDARIES}"
        );
    }
    assert_eq!(calls.borrow().len(), SEMANTIC_FAIR_TURN_MAX_BOUNDARIES);
    assert!(
        !runtime.sidecar_drain.semantic_turn_pending,
        "fair turn budget must clear semantic_turn_pending to admit waiting Core work"
    );

    // Next cycle admits and runs the waiting Core request immediately.
    let admitted_core = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    assert!(!admitted_core.failed);
    assert!(!coordinator.has_pending_request());
    assert!(
        runtime.sidecar_drain.semantic_turn_pending,
        "publishing Core must grant semantic its next guaranteed fair turn"
    );

    // Even if another Core request queues immediately, semantic runs its next
    // turn before that successor can run (preventing semantic starvation).
    coordinator.enqueue_for_test(Some(first_generation));
    let _jobs = install_jobs(
        calls.clone(),
        Some(json!({
            "status": "budget_exhausted",
            "semantic_progress_sequence": (SEMANTIC_FAIR_TURN_MAX_BOUNDARIES + 1) as u64,
            "source_records_decoded": 1,
            "source_generation_ready": false,
            "source_work_remaining": true,
        })),
    );
    let next_semantic = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    assert!(next_semantic.continue_immediately);
    assert_eq!(calls.borrow().len(), SEMANTIC_FAIR_TURN_MAX_BOUNDARIES + 1);
    assert!(coordinator.has_pending_request());
}

#[test]
fn fair_turn_duration_budget_yields_to_core_even_before_boundary_limit() {
    let mut drain = crate::daemon_scheduler::DaemonSidecarDrain::default();
    drain.record_core_publication("a".repeat(64));
    let start = Instant::now();
    let continuing = json!({
        "status": "budget_exhausted",
        "semantic_progress_sequence": 1,
        "source_generation_ready": false,
        "source_work_remaining": true,
    });

    drain.record_fair_turn_boundary(&continuing, start, start);
    assert!(drain.semantic_turn_pending);
    assert_eq!(drain.semantic_turn_boundaries_used, 1);

    drain.record_fair_turn_boundary(
        &continuing,
        start + std::time::Duration::from_secs(1),
        start + SEMANTIC_FAIR_TURN_MAX_DURATION,
    );
    assert!(
        !drain.semantic_turn_pending,
        "exceeding the wall-clock fair turn budget must yield to waiting Core work"
    );
    assert_eq!(drain.semantic_turn_boundaries_used, 0);
}

#[test]
fn single_slow_fair_turn_boundary_exhausts_duration_budget_immediately() {
    let mut drain = crate::daemon_scheduler::DaemonSidecarDrain::default();
    drain.record_core_publication("b".repeat(64));
    let boundary_started = Instant::now();
    let continuing = json!({
        "status": "budget_exhausted",
        "semantic_progress_sequence": 1,
        "source_generation_ready": false,
        "source_work_remaining": true,
    });

    // A single slow boundary (> 5s) must exhaust the fair-turn wall-clock
    // budget immediately instead of forcing a second full boundary.
    drain.record_fair_turn_boundary(
        &continuing,
        boundary_started,
        boundary_started + SEMANTIC_FAIR_TURN_MAX_DURATION + std::time::Duration::from_secs(1),
    );
    assert!(
        !drain.semantic_turn_pending,
        "a single boundary exceeding SEMANTIC_FAIR_TURN_MAX_DURATION must yield immediately"
    );
    assert_eq!(drain.semantic_turn_boundaries_used, 0);
    assert!(drain.semantic_turn_started_at.is_none());
}

#[test]
fn foreground_query_preemption_arms_idle_wakeup_for_pending_semantic_catch_up() {
    let temp = tempfile::tempdir().unwrap();
    let coordinator = CoreRefreshEngine::with_executor(Arc::new(
        |execution: SourceBackedRefreshExecution<'_>| {
            Ok(publish_empty_authoritative_generation(&execution))
        },
    ));
    coordinator.enqueue_for_test(None);
    let mut runtime = DaemonRuntime::default();
    run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();

    // Run one clean budget_exhausted semantic boundary (consecutive_failures == 0).
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    {
        let _jobs = install_jobs(
            calls.clone(),
            Some(json!({
                "status": "budget_exhausted",
                "semantic_progress_sequence": 1,
                "source_records_decoded": 1,
                "source_generation_ready": false,
                "source_work_remaining": true,
            })),
        );
        let first_slice = run_daemon_scheduler_cycle_with_activity(
            &daemon_args(),
            temp.path(),
            &mut runtime,
            None,
            true,
            None,
            Some(&coordinator),
        )
        .unwrap();
        assert!(first_slice.continue_immediately);
    }
    assert_eq!(runtime.semantic_retry.consecutive_failures, 0);
    assert!(runtime.sidecar_drain.generation.is_some());

    // Foreground query arrives and preempts the next scheduler cycle.
    let wakeup = Arc::new(crate::daemon_wakeup::DaemonWakeup::default());
    let activity = Arc::new(crate::query_service::DaemonQueryActivity::with_idle_wakeup(
        Arc::clone(&wakeup),
    ));
    let query_guard = activity.begin_request().expect("foreground query admitted");
    let preempted = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        Some(activity.as_ref()),
        Some(&coordinator),
    )
    .unwrap();
    assert!(!preempted.did_work);
    assert!(!preempted.continue_immediately);
    assert!(
        wakeup.try_take().is_none(),
        "daemon must stay quiescent while the foreground query is still active"
    );

    // Dropping the foreground query guard must immediately signal wakeup so
    // semantic resumes without waiting for next_safety_reconcile.
    drop(query_guard);
    let wake = wakeup
        .try_take()
        .expect("idle wakeup must fire immediately once the foreground query finishes");
    assert!(!wake.shutdown && !wake.timed_out && !wake.filesystem);

    // Next cycle resumes semantic immediately.
    let _jobs = install_jobs(
        calls.clone(),
        Some(json!({
            "status": "ready",
            "semantic_progress_sequence": 2,
            "source_records_decoded": 1,
            "source_generation_ready": true,
            "source_work_remaining": false,
        })),
    );
    let resumed = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        Some(activity.as_ref()),
        Some(&coordinator),
    )
    .unwrap();
    assert!(resumed.continue_immediately);
    assert_eq!(calls.borrow().len(), 2);
}

#[test]
fn non_backoff_core_refresh_failure_preserves_immediate_semantic_continuation() {
    let temp = tempfile::tempdir().unwrap();
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_flag = Arc::clone(&fail_next);
    let coordinator = CoreRefreshEngine::with_executor(Arc::new(
        move |execution: SourceBackedRefreshExecution<'_>| {
            if fail_flag.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("simulated route-terminal core failure");
            }
            Ok(publish_empty_authoritative_generation(&execution))
        },
    ));
    coordinator.enqueue_for_test(None);
    let mut runtime = DaemonRuntime::default();
    run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    let generation = pinned_generation(temp.path());

    // Run one semantic Drain slice so continuation is pending and fair turn is cleared.
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    {
        let _jobs = install_jobs(
            calls.clone(),
            Some(json!({
                "status": "budget_exhausted",
                "semantic_progress_sequence": 1,
                "source_records_decoded": 1,
                "source_generation_ready": false,
                "source_work_remaining": true,
            })),
        );
        let drained = run_daemon_scheduler_cycle_with_activity(
            &daemon_args(),
            temp.path(),
            &mut runtime,
            None,
            true,
            None,
            Some(&coordinator),
        )
        .unwrap();
        assert!(drained.continue_immediately);
    }
    assert!(!runtime.sidecar_drain.semantic_turn_pending);

    // Queue a Core refresh that fails without creating global control-plane backoff.
    fail_next.store(true, std::sync::atomic::Ordering::SeqCst);
    coordinator.enqueue_for_test(Some(generation));
    let failed_core = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    assert!(failed_core.failed);
    assert!(runtime.history_retry.ready());
    assert!(!coordinator.has_pending_request());
    assert!(
        failed_core.continue_immediately,
        "non-backoff Core failure must keep continue_immediately so pending semantic catch-up resumes immediately"
    );
}

#[test]
fn semantic_drain_clears_fair_turn_so_waiting_core_runs_next_without_extra_delay() {
    let temp = tempfile::tempdir().unwrap();
    let coordinator = CoreRefreshEngine::with_executor(Arc::new(
        |execution: SourceBackedRefreshExecution<'_>| {
            Ok(publish_empty_authoritative_generation(&execution))
        },
    ));
    coordinator.enqueue_for_test(None);
    let mut runtime = DaemonRuntime::default();
    run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    let generation = pinned_generation(temp.path());

    // No Core request pending yet: scheduler runs Drain and clears fair turn.
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    {
        let _jobs = install_jobs(
            calls.clone(),
            Some(json!({
                "status": "budget_exhausted",
                "semantic_progress_sequence": 1,
                "source_records_decoded": 1,
                "source_generation_ready": false,
                "source_work_remaining": true,
            })),
        );
        let drained = run_daemon_scheduler_cycle_with_activity(
            &daemon_args(),
            temp.path(),
            &mut runtime,
            None,
            true,
            None,
            Some(&coordinator),
        )
        .unwrap();
        assert!(drained.continue_immediately);
    }
    assert!(!runtime.sidecar_drain.semantic_turn_pending);

    // Core request arrives after Drain yielded: Core runs immediately on next cycle.
    coordinator.enqueue_for_test(Some(generation));
    let core = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        temp.path(),
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    assert!(!core.failed);
    assert!(!coordinator.has_pending_request());
    assert_eq!(calls.borrow().len(), 1);
}

#[test]
fn dirty_route_admission_failure_does_not_hot_spin_and_lets_semantic_advance() {
    let temp = tempfile::tempdir().unwrap();
    let data_root = temp.path().join("data");
    ctx_history_platform::platform_security::establish_private_data_root(&data_root).unwrap();
    let inside_root = data_root.join("inside-data-root.jsonl");
    std::fs::write(&inside_root, b"retained record\n").unwrap();
    let mut registry = ctx_history_capture::SourceBackedProviderRegistry::new();
    let route = ctx_history_capture::SourceBackedRoute::automatic(
        ctx_history_capture::ProviderSource {
            provider: ctx_history_core::CaptureProvider::Codex,
            path: inside_root,
            exists: true,
            source_format: "codex_history_jsonl",
            source_kind: ctx_history_capture::ProviderSourceKind::NativeHistory,
            import_support: ctx_history_capture::ProviderImportSupport::Native,
            catalog_support: ctx_history_capture::ProviderCatalogSupport::None,
            status: ctx_history_capture::ProviderSourceStatus::Available,
            unsupported_reason: None,
            route_provenance: Default::default(),
        },
        ctx_history_capture::SourceBackedSelectorAuthority::DiscoveredWinner,
        ctx_history_capture::SourceBackedRouteDriver::new(|_| Ok(()), |_| false, |_| true),
    )
    .unwrap();
    let dirty_route = route.metadata().route_identity.clone().unwrap();
    registry.register(route);
    let watch_catalog = registry.watch_catalog();

    let executor_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_executor_calls = Arc::clone(&executor_calls);
    let coordinator = CoreRefreshEngine::with_runtime_for_test(
        Arc::new(move |execution: SourceBackedRefreshExecution<'_>| {
            observed_executor_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(publish_empty_authoritative_generation(&execution))
        }),
        Arc::new(|_data_root, _catalog| Ok(std::collections::BTreeMap::new())),
        Arc::new(ctx_daemon_runtime::write_daemon_job_status),
    );
    coordinator.enqueue_for_test(None);
    let mut runtime = DaemonRuntime::default();
    run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        &data_root,
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    assert_eq!(executor_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Run one semantic Drain slice so continuation is pending and fair turn is cleared.
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    {
        let _jobs = install_jobs(
            calls.clone(),
            Some(json!({
                "status": "budget_exhausted",
                "semantic_progress_sequence": 1,
                "source_records_decoded": 1,
                "source_generation_ready": false,
                "source_work_remaining": true,
            })),
        );
        let drained = run_daemon_scheduler_cycle_with_activity(
            &daemon_args(),
            &data_root,
            &mut runtime,
            None,
            true,
            None,
            Some(&coordinator),
        )
        .unwrap();
        assert!(drained.continue_immediately);
    }
    assert!(!runtime.sidecar_drain.semantic_turn_pending);
    assert_eq!(calls.borrow().len(), 1);

    // Install the watch catalog whose automatic root sits inside `data_root` so
    // exact dirty-route admission fails without running the executor or clearing
    // the due dirty route.
    coordinator.install_watch_catalog(watch_catalog);
    coordinator.record_watch_routes(
        [(dirty_route.clone(), EventWatermark::new(1, 1))],
        source_route_ledger_now_ms().saturating_sub(10_000),
    );
    assert_eq!(
        coordinator.next_dirty_route_due_in_ms(source_route_ledger_now_ms()),
        Some(0)
    );
    let failed_dirty = run_daemon_scheduler_cycle_with_activity(
        &daemon_args(),
        &data_root,
        &mut runtime,
        None,
        true,
        None,
        Some(&coordinator),
    )
    .unwrap();
    assert!(failed_dirty.failed);
    assert!(!failed_dirty.did_work);
    assert_eq!(
        coordinator.next_dirty_route_due_in_ms(source_route_ledger_now_ms()),
        Some(0),
        "failed dirty-route admission leaves the route immediately due"
    );
    assert!(
        !failed_dirty.continue_immediately,
        "failed dirty-route admission must back off via daemon_wait_plan instead of hot-spinning"
    );
    assert!(
        runtime.sidecar_drain.semantic_turn_pending,
        "failed dirty-route admission must arm a bounded semantic fair turn so semantic does not starve"
    );
    assert_eq!(executor_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // On the next wakeup, semantic runs its bounded fair turn instead of retrying the broken admission.
    {
        let _jobs = install_jobs(
            calls.clone(),
            Some(json!({
                "status": "budget_exhausted",
                "semantic_progress_sequence": 2,
                "source_records_decoded": 1,
                "source_generation_ready": false,
                "source_work_remaining": true,
            })),
        );
        let semantic_step = run_daemon_scheduler_cycle_with_activity(
            &daemon_args(),
            &data_root,
            &mut runtime,
            None,
            true,
            None,
            Some(&coordinator),
        )
        .unwrap();
        assert!(semantic_step.did_work);
    }
    assert_eq!(calls.borrow().len(), 2);
    assert_eq!(executor_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

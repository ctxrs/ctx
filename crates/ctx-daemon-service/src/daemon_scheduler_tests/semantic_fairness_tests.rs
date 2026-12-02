use std::time::Instant;

use super::*;
use crate::daemon_scheduler::semantic_fairness::{
    SEMANTIC_FAIR_TURN_MAX_BOUNDARIES, SEMANTIC_FAIR_TURN_MAX_DURATION,
};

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

    drain.record_fair_turn_boundary(&continuing, start);
    assert!(drain.semantic_turn_pending);
    assert_eq!(drain.semantic_turn_boundaries_used, 1);

    drain.record_fair_turn_boundary(&continuing, start + SEMANTIC_FAIR_TURN_MAX_DURATION);
    assert!(
        !drain.semantic_turn_pending,
        "exceeding the wall-clock fair turn budget must yield to waiting Core work"
    );
    assert_eq!(drain.semantic_turn_boundaries_used, 0);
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

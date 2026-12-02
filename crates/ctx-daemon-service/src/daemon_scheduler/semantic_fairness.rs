use std::time::{Duration, Instant};

use ctx_semantic_index::SourceBackedReconciliationBudget;

/// Bounds one uninterrupted semantic drain slice so daemon heartbeats, config
/// reloads, scheduled imports, watch recovery, and newly arriving Core work
/// never wait behind a multi-hour corpus re-embed.
pub(crate) const DAEMON_SEMANTIC_DRAIN_BUDGET: SourceBackedReconciliationBudget =
    SourceBackedReconciliationBudget {
        max_boundaries: 16,
        max_duration: Duration::from_secs(2),
    };

/// Guarantees semantic a bounded fair turn before yielding to waiting Core
/// work. Four boundaries cover a typical single-source incremental catch-up
/// (page + source finalization + generation acknowledgement) so short catch-ups
/// still reach `ready` before a queued Core successor, while long re-embeds
/// yield promptly so Core freshness is never starved.
pub(crate) const SEMANTIC_FAIR_TURN_MAX_BOUNDARIES: usize = 4;
pub(crate) const SEMANTIC_FAIR_TURN_MAX_DURATION: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct DaemonSidecarDrain {
    pub(crate) generation: Option<String>,
    pub(crate) semantic_attempted_generation: Option<String>,
    pub(crate) semantic_turn_pending: bool,
    pub(crate) semantic_turn_boundaries_used: usize,
    pub(crate) semantic_turn_started_at: Option<Instant>,
}

impl DaemonSidecarDrain {
    pub(super) fn record_core_publication(&mut self, generation: String) {
        self.generation = Some(generation);
        self.semantic_attempted_generation = None;
        self.semantic_turn_pending = true;
        self.semantic_turn_boundaries_used = 0;
        self.semantic_turn_started_at = None;
    }

    pub(super) fn clear_fair_turn(&mut self) {
        self.semantic_turn_pending = false;
        self.semantic_turn_boundaries_used = 0;
        self.semantic_turn_started_at = None;
    }

    pub(super) fn record_fair_turn_boundary(
        &mut self,
        job: &serde_json::Value,
        boundary_started: Instant,
        now: Instant,
    ) {
        if !semantic_turn_continues(job) {
            self.clear_fair_turn();
            return;
        }
        let started = *self
            .semantic_turn_started_at
            .get_or_insert(boundary_started);
        self.semantic_turn_boundaries_used = self.semantic_turn_boundaries_used.saturating_add(1);
        if self.semantic_turn_boundaries_used >= SEMANTIC_FAIR_TURN_MAX_BOUNDARIES
            || now.saturating_duration_since(started) >= SEMANTIC_FAIR_TURN_MAX_DURATION
        {
            self.clear_fair_turn();
        } else {
            self.semantic_turn_pending = true;
        }
    }
}

pub(super) fn semantic_turn_continues(job: &serde_json::Value) -> bool {
    job.get("status").and_then(serde_json::Value::as_str) == Some("budget_exhausted")
        && job
            .get("semantic_progress_sequence")
            .and_then(serde_json::Value::as_u64)
            .is_some()
        && job
            .get("source_generation_ready")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        && job
            .get("source_work_remaining")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

pub(crate) fn restore_daemon_consumer_retries(
    runtime: &mut crate::daemon::DaemonRuntime,
    data_root: &std::path::Path,
) {
    let semantic = crate::paths_status::read_daemon_job_status(
        &crate::paths_status::daemon_semantic_job_path(data_root),
    );
    restore_consumer_retry(&mut runtime.semantic_retry, semantic.as_ref());
    let core = crate::paths_status::read_daemon_job_status(
        &crate::paths_status::daemon_core_refresh_job_path(data_root),
    );
    let core_generation = core
        .as_ref()
        .and_then(|job| job.get("published_generation"))
        .and_then(serde_json::Value::as_str);
    let semantic_generation = semantic
        .as_ref()
        .and_then(|job| job.get("core_generation_id"))
        .and_then(serde_json::Value::as_str);
    let generation = core_generation.or(semantic_generation);
    if semantic.as_ref().is_some_and(semantic_turn_continues)
        || core_generation.is_some_and(|generation| semantic_generation != Some(generation))
    {
        runtime.sidecar_drain.generation = generation.map(str::to_owned);
        runtime.sidecar_drain.semantic_turn_pending = true;
    }
}

fn restore_consumer_retry(
    backoff: &mut crate::daemon_retry::DaemonRetryBackoff,
    status: Option<&serde_json::Value>,
) {
    backoff.restore(status);
    let persisted_failures = status
        .and_then(|status| status.get("consecutive_failures"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32;
    if backoff.consecutive_failures == 0
        && persisted_failures > 0
        && status
            .and_then(|status| status.get("retryable"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        backoff.consecutive_failures = persisted_failures;
    }
}

#[derive(Clone, Copy)]
pub(super) enum DaemonSemanticCatchUpBudget {
    Drain,
    OneDurableBoundary,
}

#[derive(Clone, Copy)]
pub(super) struct DaemonSemanticGeneration<'a> {
    pub(super) source_generation:
        &'a crate::source_backed_refresh_coordinator::PinnedSourceBackedGeneration,
    pub(super) contract: &'a ctx_semantic_index::SemanticModelContract,
}

#[derive(Clone, Copy)]
pub(crate) struct DaemonSemanticJobPorts<'a> {
    pub(crate) artifact_fetcher: &'a dyn ctx_semantic_model::ArtifactFetcher,
    pub(crate) config: &'a dyn crate::DaemonConfigPort,
}

pub(crate) struct DaemonSchedulerPorts<'a, N: ?Sized> {
    pub(crate) generation_published: &'a N,
    pub(crate) semantic: DaemonSemanticJobPorts<'a>,
    pub(crate) observation: &'a dyn crate::DaemonObservationPort,
}

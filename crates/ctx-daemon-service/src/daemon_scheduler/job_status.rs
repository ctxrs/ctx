use std::{
    path::Path,
    time::{Duration as StdDuration, Instant},
};

use anyhow::Result;
use ctx_history_core::utc_now;
use serde_json::{json, Value};

use crate::{
    analytics::{
        DaemonBacklogV1, DaemonBackoffV1, DaemonCoverageV1, DaemonCycleStateV1,
        DaemonHistoryFreshnessV1,
    },
    compact_json,
    daemon::DaemonIteration,
    daemon_retry::{semantic_failure_class_from_job, DaemonRetryBackoff},
    paths_status::{daemon_core_refresh_job_path, read_daemon_job_status, write_daemon_job_status},
    source_backed_refresh_coordinator::CoreRefreshEngine,
};

pub(super) fn core_refresh_completed(failed: bool, job: &Value) -> bool {
    !failed && job.get("status").and_then(Value::as_str) == Some("completed")
}

pub(super) fn core_refresh_has_active_automatic_retry(job: &Value) -> bool {
    matches!(
        job.get("automatic_retry")
            .and_then(|retry| retry.get("state"))
            .and_then(Value::as_str),
        Some("confirming" | "mixed")
    )
}

pub(super) fn core_refresh_iteration(
    did_work: bool,
    failed: bool,
    cancelled_by_shutdown: bool,
    coordinator: Option<&CoreRefreshEngine>,
    job: &Value,
) -> DaemonIteration {
    let mut iteration = DaemonIteration::new(did_work, failed, daemon_core_cycle_state(job));
    iteration.cancelled_by_shutdown = cancelled_by_shutdown;
    let has_pending_route_retry = core_refresh_has_active_automatic_retry(job)
        || coordinator.is_some_and(|coordinator| coordinator.has_pending_failed_route_retries());
    iteration.core_refresh_succeeded =
        core_refresh_completed(failed, job) && !has_pending_route_retry;
    iteration
}

pub(super) fn with_provider_refresh(
    mut iteration: DaemonIteration,
    job: &Value,
    successor_pending: bool,
    terminal_persistence_pending: bool,
    observation: &dyn crate::DaemonObservationPort,
) -> DaemonIteration {
    if !terminal_persistence_pending && !iteration.cancelled_by_shutdown {
        if let Some(event) = observation.provider_refresh_event(job, successor_pending) {
            iteration.provider_refresh_events.push(event);
        }
    }
    iteration
}

pub(super) fn daemon_core_cycle_state(job: &Value) -> DaemonCycleStateV1 {
    let history_backoff = daemon_job_in_retry_backoff(job);
    DaemonCycleStateV1::new(
        daemon_core_freshness(job, history_backoff),
        DaemonBacklogV1::Unknown,
        DaemonCoverageV1::Unknown,
        if history_backoff {
            DaemonBackoffV1::History
        } else {
            DaemonBackoffV1::None
        },
    )
}

fn daemon_job_in_retry_backoff(job: &Value) -> bool {
    job.get("reason").and_then(Value::as_str) == Some("retry_backoff")
        || (job.get("retryable").and_then(Value::as_bool) == Some(true)
            && job
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0)
}

fn daemon_core_freshness(job: &Value, backoff: bool) -> DaemonHistoryFreshnessV1 {
    if daemon_job_failed(job) {
        return DaemonHistoryFreshnessV1::Failed;
    }
    if backoff {
        return DaemonHistoryFreshnessV1::Backoff;
    }
    if job.get("status").and_then(Value::as_str) == Some("completed") {
        return DaemonHistoryFreshnessV1::Current;
    }
    DaemonHistoryFreshnessV1::Unknown
}

pub(super) fn core_refresh_failed_job(data_root: &Path, message: String) -> Value {
    core_scheduler_job(data_root, "failed", None, Some(message))
}

pub(super) fn core_refresh_retry_backoff_job(
    data_root: &Path,
    backoff: &DaemonRetryBackoff,
) -> Value {
    let mut job = core_scheduler_job(
        data_root,
        "skipped",
        Some("retry_backoff"),
        read_daemon_job_status(&daemon_core_refresh_job_path(data_root)).and_then(|job| {
            job.get("last_error")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
    );
    preserve_daemon_retry_state(&mut job, backoff);
    job
}

fn core_scheduler_job(
    data_root: &Path,
    status: &str,
    reason: Option<&str>,
    last_error: Option<String>,
) -> Value {
    let previous = read_daemon_job_status(&daemon_core_refresh_job_path(data_root));
    compact_json(json!({
        "mode": "background",
        "owner": "daemon",
        "kind": "core_refresh",
        "status": status,
        "reason": reason,
        "last_run_at_ms": utc_now().timestamp_millis(),
        "previous_generation": previous
            .as_ref()
            .and_then(|job| job.get("previous_generation"))
            .cloned(),
        "published_generation": previous
            .as_ref()
            .and_then(|job| job.get("published_generation"))
            .cloned(),
        "daemon_mode": "full",
        "trigger": "periodic",
        "trigger_provenance": "daemon_scheduler",
        "last_error": last_error,
    }))
}

fn preserve_daemon_retry_state(job: &mut Value, backoff: &DaemonRetryBackoff) {
    if backoff.ready() {
        return;
    }
    job["retryable"] = Value::Bool(true);
    job["retry_after_ms"] = json!(backoff.retry_after_ms().unwrap_or(0));
    job["consecutive_failures"] = json!(backoff.consecutive_failures);
    job["retry_not_before_at_ms"] = json!(backoff.retry_not_before_at_ms);
}

pub(crate) fn record_daemon_job_retry(backoff: &mut DaemonRetryBackoff, mut job: Value) -> Value {
    if daemon_job_should_backoff(&job) {
        let delay = backoff.record_failure();
        job["retryable"] = Value::Bool(true);
        job["retry_after_ms"] = json!(delay.as_millis() as u64);
        job["consecutive_failures"] = json!(backoff.consecutive_failures);
        job["retry_not_before_at_ms"] = json!(backoff.retry_not_before_at_ms);
    } else if job.get("reason").and_then(Value::as_str) != Some("retry_backoff") {
        backoff.reset();
    }
    job
}

pub(crate) fn daemon_job_should_backoff(job: &Value) -> bool {
    if let Some(class) = semantic_failure_class_from_job(job) {
        return class.retries_with_backoff();
    }
    daemon_job_failed(job)
        || (job.get("reason").and_then(Value::as_str) != Some("retry_backoff")
            && (job.get("retryable").and_then(Value::as_bool) == Some(true)
                || (job.get("status").and_then(Value::as_str) == Some("skipped")
                    && job.get("last_error").and_then(Value::as_str).is_some())))
}

pub(crate) fn daemon_job_failed(value: &Value) -> bool {
    value.get("status").and_then(Value::as_str) == Some("failed")
}

pub(super) fn daemon_semantic_job_did_work(value: &Value) -> bool {
    value
        .get("indexed_chunks")
        .and_then(Value::as_u64)
        .is_some_and(|chunks| chunks > 0)
        || value
            .get("source_records_decoded")
            .and_then(Value::as_u64)
            .is_some_and(|records| records > 0)
        // Committed progress counts even when no source document needed decoding.
        || value
            .get("semantic_progress_sequence")
            .is_some_and(Value::is_u64)
}

pub(super) fn write_daemon_job_status_unless_deadline_skip(
    path: &Path,
    value: &Value,
) -> Result<()> {
    if value.get("status").and_then(Value::as_str) == Some("skipped")
        && value.get("reason").and_then(Value::as_str) == Some("daemon_deadline")
        && path.exists()
    {
        return Ok(());
    }
    write_daemon_job_status(path, value)
}

fn daemon_deadline_remaining(deadline: Option<Instant>) -> Option<StdDuration> {
    deadline.and_then(|deadline| deadline.checked_duration_since(Instant::now()))
}

pub(crate) fn daemon_deadline_has_min_budget(deadline: Option<Instant>, min_secs: u64) -> bool {
    let Some(remaining) = daemon_deadline_remaining(deadline) else {
        return deadline.is_none();
    };
    remaining >= StdDuration::from_secs(min_secs)
}

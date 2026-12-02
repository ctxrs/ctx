use std::{path::Path, time::Instant};

use anyhow::Result;
use serde_json::{json, Value};

use crate::{
    daemon::DaemonRuntime,
    daemon_retry::{semantic_failure_class_from_job, SemanticFailureClass},
    daemon_worker::semantic_index_contract,
};

use super::{
    daemon_consumer_retry_due, daemon_deadline_has_min_budget, daemon_job_should_backoff,
    daemon_mode_runs_core_semantic_projection, daemon_semantic_job_path, pin_published_generation,
    read_daemon_job_status, DaemonSemanticGeneration, DAEMON_MIN_REMAINING_FOR_JOB_SECS,
};

pub(super) fn bind_semantic_generation(
    data_root: &Path,
    mut job: Value,
    generation: DaemonSemanticGeneration<'_>,
) -> Value {
    let semantic_contract = generation.contract;
    job["model_key"] = Value::String(semantic_contract.model_key().to_owned());
    job["model_contract_fingerprint"] = Value::String(semantic_contract.fingerprint().to_owned());
    if let Ok(fingerprint) =
        ctx_semantic_index::source_backed_semantic_contract_fingerprint(semantic_contract)
    {
        job["source_contract_fingerprint"] = Value::String(fingerprint);
    }
    job["core_generation_id"] =
        Value::String(generation.source_generation.generation_id().to_owned());
    // Retry, resource, and deadline receipts have no semantic work of their
    // own. Carry the same-target durable sequence forward so status churn can
    // neither erase nor regress the CLI's sole progress authority.
    if let Some(previous) = read_daemon_job_status(&daemon_semantic_job_path(data_root))
        .filter(|previous| target_matches(previous, &job))
    {
        if let Some(previous_sequence) = sequence(&previous) {
            let current = sequence(&job).unwrap_or_default();
            if previous_sequence > current {
                job["semantic_progress_sequence"] = json!(previous_sequence);
            }
        }
        if job.get("sources_completed").is_none() {
            if let Some(completed) = previous.get("sources_completed").and_then(Value::as_u64) {
                job["sources_completed"] = json!(completed);
            }
        }
        if job.get("sources_total").is_none() {
            if let Some(total) = previous.get("sources_total").and_then(Value::as_u64) {
                job["sources_total"] = json!(total);
            }
        }
    }
    job
}

fn sequence(job: &Value) -> Option<u64> {
    job.get("semantic_progress_sequence")
        .and_then(Value::as_u64)
        .filter(|sequence| *sequence > 0)
}

fn target_matches(left: &Value, right: &Value) -> bool {
    [
        "core_generation_id",
        "model_contract_fingerprint",
        "source_contract_fingerprint",
    ]
    .into_iter()
    .all(|field| {
        left.get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| right.get(field).and_then(Value::as_str) == Some(value))
    })
}

pub(super) fn semantic_generation_needs_catch_up(
    data_root: &Path,
    core_generation_id: &str,
    semantic_contract: &ctx_semantic_index::SemanticModelContract,
) -> bool {
    let Ok(contract_fingerprint) =
        ctx_semantic_index::source_backed_semantic_contract_fingerprint(semantic_contract)
    else {
        return true;
    };
    let Some(job) = read_daemon_job_status(&daemon_semantic_job_path(data_root)) else {
        return true;
    };
    job.get("core_generation_id").and_then(Value::as_str) != Some(core_generation_id)
        || job.get("status").and_then(Value::as_str) != Some("ready")
        || job
            .get("source_contract_fingerprint")
            .and_then(Value::as_str)
            != Some(contract_fingerprint.as_str())
}

pub(super) fn semantic_page_continuation_pending(
    data_root: &Path,
    core_generation_id: &str,
    semantic_contract: &ctx_semantic_index::SemanticModelContract,
) -> bool {
    let Ok(contract_fingerprint) =
        ctx_semantic_index::source_backed_semantic_contract_fingerprint(semantic_contract)
    else {
        return false;
    };
    read_daemon_job_status(&daemon_semantic_job_path(data_root)).is_some_and(|job| {
        job.get("core_generation_id").and_then(Value::as_str) == Some(core_generation_id)
            && job
                .get("source_contract_fingerprint")
                .and_then(Value::as_str)
                == Some(contract_fingerprint.as_str())
            && job.get("source_generation_ready").and_then(Value::as_bool) == Some(false)
            && job.get("source_work_remaining").and_then(Value::as_bool) == Some(true)
            && !daemon_job_should_backoff(&job)
    })
}

pub(super) fn prepare_semantic_retry_for_generation(
    runtime: &mut DaemonRuntime,
    data_root: &Path,
    core_generation_id: &str,
    semantic_contract: &ctx_semantic_index::SemanticModelContract,
) {
    let expected_contract_fingerprint =
        ctx_semantic_index::source_backed_semantic_contract_fingerprint(semantic_contract).ok();
    let status_binding = read_daemon_job_status(&daemon_semantic_job_path(data_root)).map(|job| {
        (
            job.get("core_generation_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            job.get("source_contract_fingerprint")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
    });
    let status_matches = expected_contract_fingerprint
        .as_ref()
        .is_some_and(|expected| {
            status_binding.is_some_and(|(generation, contract)| {
                generation.as_deref() == Some(core_generation_id)
                    && contract.as_deref() == Some(expected.as_str())
            })
        });
    if !status_matches {
        runtime.semantic_retry.reset();
        if !runtime.semantic_blocked_job.as_ref().is_some_and(|job| {
            semantic_failure_class_from_job(job) == Some(SemanticFailureClass::Permanent)
        }) {
            runtime.semantic_blocked_job = None;
        }
    }
}

pub(super) fn semantic_catch_up_pending(
    data_root: &Path,
    runtime: &DaemonRuntime,
    semantic_enabled: bool,
    deadline: Option<Instant>,
) -> bool {
    if !semantic_enabled
        || !daemon_mode_runs_core_semantic_projection(runtime.config.daemon.mode)
        || runtime.semantic_blocked_job.is_some()
        || !daemon_deadline_has_min_budget(deadline, DAEMON_MIN_REMAINING_FOR_JOB_SECS)
    {
        return false;
    }
    let Ok(Some(generation)) = pin_published_generation(data_root) else {
        return false;
    };
    let Ok(semantic_contract) = selected_semantic_contract(runtime) else {
        return false;
    };
    let generation_id = generation.generation_id();
    let page_continuation_pending =
        semantic_page_continuation_pending(data_root, generation_id, &semantic_contract);
    let retry_due = daemon_consumer_retry_due(runtime);
    if runtime.sidecar_drain.generation.as_deref() == Some(generation_id)
        && runtime
            .sidecar_drain
            .semantic_attempted_generation
            .as_deref()
            == Some(generation_id)
        && !page_continuation_pending
        && !retry_due
    {
        return false;
    }
    if !semantic_generation_needs_catch_up(data_root, generation_id, &semantic_contract) {
        return false;
    }
    let new_generation_pending = runtime.sidecar_drain.generation.as_deref() == Some(generation_id)
        && runtime
            .sidecar_drain
            .semantic_attempted_generation
            .as_deref()
            != Some(generation_id);
    runtime.semantic_retry.ready() || page_continuation_pending || new_generation_pending
}

pub(super) fn selected_semantic_contract(
    runtime: &DaemonRuntime,
) -> Result<ctx_semantic_index::SemanticModelContract> {
    if let Some(executor) = runtime.semantic_executor.as_ref() {
        let active = executor.executor().contract();
        let selected = runtime.config.semantic_executor.contract();
        if active.fingerprint() != selected.fingerprint() {
            return Err(anyhow::anyhow!(
                "active semantic executor contract is stale for the selected configuration"
            ));
        }
        return semantic_index_contract(active);
    }
    semantic_index_contract(runtime.config.semantic_executor.contract())
}

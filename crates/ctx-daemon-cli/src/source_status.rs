use std::path::Path;

use anyhow::Result;
use ctx_history_index::{
    current_source_generation_policy, current_source_generation_policy_hash, VerifiedIndex,
};
use ctx_history_read_application::{history_health_report, HistoryHealthReport};
use ctx_semantic_index::{
    source_backed_semantic_vector_path, SemanticVectorStore, SourceBackedGenerationReadiness,
};
use serde_json::{json, Value};

use crate::{compact_json, composition::DaemonRuntimeConfig};

use super::paths_status::{
    daemon_core_refresh_job_path, daemon_report_with_config, daemon_semantic_job_path,
    read_daemon_job_status,
};

const SEARCH_DIRECTORY: &str = "search";
const LEXICAL_DIRECTORY: &str = "lexical";
const MAX_SAFE_PUBLIC_JSON_COUNTER: u64 = (1_u64 << 53) - 1;

#[derive(Clone, Copy)]
struct PublicSemanticDocumentCounts {
    semantic_documents: u64,
    projected_documents: u64,
    filtered_documents: u64,
}

impl PublicSemanticDocumentCounts {
    fn new(semantic_documents: u64, projected_documents: u64) -> Result<Self> {
        let semantic_documents =
            validate_public_semantic_counter("semantic_documents", semantic_documents)?;
        let projected_documents =
            validate_public_semantic_counter("projected_documents", projected_documents)?;
        let filtered_documents = semantic_documents
            .checked_sub(projected_documents)
            .ok_or_else(|| anyhow::anyhow!("projected_documents exceeds semantic_documents"))?;
        let filtered_documents =
            validate_public_semantic_counter("filtered_documents", filtered_documents)?;
        Ok(Self {
            semantic_documents,
            projected_documents,
            filtered_documents,
        })
    }
}

fn validate_public_semantic_counter(field: &'static str, value: u64) -> Result<u64> {
    if value > MAX_SAFE_PUBLIC_JSON_COUNTER {
        return Err(anyhow::anyhow!(
            "{field} exceeds maximum {MAX_SAFE_PUBLIC_JSON_COUNTER}"
        ));
    }
    Ok(value)
}

pub struct SourceEpochStatus {
    pub initialized: bool,
    pub indexed_items: Option<u64>,
    pub indexed_sessions: Option<u64>,
    pub indexed_events: Option<u64>,
    pub indexed_sources: Option<u64>,
    pub health: Option<HistoryHealthReport>,
    pub report: Value,
}

pub fn source_epoch_status_report(
    data_root: &Path,
    config: &DaemonRuntimeConfig,
) -> Result<SourceEpochStatus> {
    let current_policy = current_source_generation_policy();
    let current_policy_hash = current_source_generation_policy_hash()?;
    let refresh_job = read_daemon_job_status(&daemon_core_refresh_job_path(data_root));
    let (lexical, index) = lexical_report(
        data_root,
        refresh_job.as_ref(),
        &current_policy_hash,
        serde_json::to_value(&current_policy)?,
        config.daemon.enabled,
    );
    let admitted_index = matches!(
        lexical.get("status").and_then(Value::as_str),
        Some("ready" | "rebuilding" | "awaiting_upgrade")
    )
    .then_some(index.as_ref())
    .flatten();
    let history_epoch = history_epoch_report(&lexical, admitted_index);
    let initialized = admitted_index.is_some();
    let generation_id = index.as_ref().map(|index| index.generation_id().to_owned());
    let admitted_generation_id = admitted_index.map(|index| index.generation_id().to_owned());
    let daemon = source_daemon_report(data_root, config);
    let catalog = catalog_report(admitted_generation_id.as_deref(), admitted_index);
    let mut semantic = semantic_report(data_root, config, admitted_index);
    // Projection readiness and a background failure are independent facts.
    // Keep the projection inventory, but do not call a failed startup progress.
    if semantic.get("enabled").and_then(Value::as_bool) == Some(true) {
        if let Some(job) = daemon.pointer("/jobs/semantic_index").filter(|job| {
            matches!(
                job.get("status").and_then(Value::as_str),
                Some("failed" | "unavailable")
            )
        }) {
            semantic["status"] = json!("unavailable");
            semantic["reason"] = job
                .get("reason")
                .cloned()
                .unwrap_or_else(|| json!("daemon_semantic_job_failed"));
            if let Some(error) = job.get("last_error") {
                semantic["last_error"] = error.clone();
            }
        }
    }
    attach_catch_up_status(
        &mut semantic,
        read_daemon_job_status(&daemon_semantic_job_path(data_root)),
    );
    let refresh = refresh_report(refresh_job.as_ref(), generation_id.as_deref(), &daemon);
    let mut health = admitted_index.map(history_health_report).transpose()?;
    if let Some(health) = health.as_mut() {
        let (source_failures, rejected_records) = refresh_diagnostic_totals(&refresh);
        health.record_refresh_diagnostics(source_failures, rejected_records);
    }

    let indexed_items = admitted_index.map(VerifiedIndex::document_count);
    let indexed_events = indexed_items;
    let indexed_sources = admitted_index.map(|index| index.certified_source_count() as u64);
    let indexed_sessions = admitted_index
        .map(|index| index.session_count())
        .transpose()?;

    let mut report = compact_json(json!({
        "schema_version": 3,
        "initialized": initialized,
        "data_root": data_root,
        "config_path": data_root.join(ctx_app_config::CONFIG_FILE),
        "history_epoch": history_epoch,
        "lexical": lexical,
        "catalog": catalog,
        "refresh": refresh,
        "semantic": semantic,
        "daemon": daemon,
        "indexed_items": indexed_items,
        "indexed_sessions": indexed_sessions,
        "indexed_events": indexed_events,
        "indexed_sources": indexed_sources,
        "read_only": true,
    }));
    if config.semantic_builtin_throttling_effective().is_none() {
        report["semantic"]["builtin_throttling"]["effective"] = Value::Null;
        if report
            .pointer("/daemon/config_reload/requested/semantic_builtin_throttling_configured")
            .is_some()
        {
            report["daemon"]["config_reload"]["requested"]
                ["semantic_builtin_throttling_effective"] = Value::Null;
        }
    }
    if report
        .pointer("/daemon/config_reload/applied/semantic_executor")
        .and_then(Value::as_str)
        .is_some_and(|executor| executor != "builtin")
        && report
            .pointer("/daemon/config_reload/applied/semantic_builtin_throttling_configured")
            .is_some()
    {
        report["daemon"]["config_reload"]["applied"]["semantic_builtin_throttling_effective"] =
            Value::Null;
    }

    Ok(SourceEpochStatus {
        initialized,
        indexed_items,
        indexed_sessions,
        indexed_events,
        indexed_sources,
        health,
        report,
    })
}

fn refresh_diagnostic_totals(refresh: &Value) -> (u64, u64) {
    let diagnostics = refresh.get("diagnostics");
    (
        diagnostics
            .and_then(|value| value.get("source_failure_total"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        diagnostics
            .and_then(|value| value.get("rejected_record_total"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
}

fn attach_catch_up_status(report: &mut Value, status: Option<Value>) {
    if let Some(status) = status {
        report["catch_up"] = status;
    }
}

fn source_daemon_report(data_root: &Path, config: &DaemonRuntimeConfig) -> Value {
    let mut daemon = daemon_report_with_config(data_root, true, config);
    if let Some(jobs) = daemon.get_mut("jobs").and_then(Value::as_object_mut) {
        jobs.retain(|name, _| matches!(name.as_str(), "core_refresh" | "semantic_index"));
    }
    daemon
}

fn refresh_report(job: Option<&Value>, generation_id: Option<&str>, daemon: &Value) -> Value {
    let Some(job) = job else {
        return compact_json(json!({
            "status": "unavailable",
            "reason": if daemon.get("running").and_then(Value::as_bool) == Some(true) {
                "refresh_not_observed"
            } else {
                "daemon_unavailable"
            },
        }));
    };
    let request_state = job.get("request_state").and_then(Value::as_str);
    let published_generation = job.get("published_generation").and_then(Value::as_str);
    let generation_matches = generation_id.is_some() && generation_id == published_generation;
    let receipt = job.get("receipt");
    let outcome = receipt
        .and_then(|receipt| receipt.get("outcome"))
        .or_else(|| job.get("outcome"))
        .and_then(Value::as_str);
    let source_failures = receipt
        .and_then(|receipt| receipt.get("source_failure_total"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let has_source_failures = source_failures > 0
        || matches!(
            outcome,
            Some(
                "completed_with_source_failures" | "completed_with_rejections_and_source_failures"
            )
        );
    let retryable = job
        .get("structured_outcome")
        .and_then(|outcome| outcome.get("retryable"))
        .and_then(Value::as_bool)
        .or_else(|| job.get("retryable").and_then(Value::as_bool))
        .unwrap_or(false);
    let automatic_retry_state = job
        .get("automatic_retry")
        .and_then(|automatic_retry| automatic_retry.get("state"))
        .and_then(Value::as_str);
    let daemon_enabled = daemon.get("enabled").and_then(Value::as_bool) == Some(true);
    let daemon_running = daemon.get("running").and_then(Value::as_bool) == Some(true);
    let (status, reason) = match automatic_retry_state {
        Some("confirming" | "paused" | "mixed") if !daemon_enabled || !daemon_running => {
            if daemon_running
                && (matches!(
                    request_state,
                    Some("admission_pending" | "queued" | "running")
                ) || job
                    .get("queued_successors")
                    .and_then(Value::as_array)
                    .is_some_and(|successors| {
                        // Terminal roots retain admitted successors until the
                        // finite owner advances; the root alone is historical.
                        successors.iter().any(|successor| {
                            matches!(
                                successor.get("request_state").and_then(Value::as_str),
                                Some("admission_pending" | "queued")
                            )
                        })
                    }))
            {
                ("pending", Some("core_refresh_pending"))
            } else if daemon_enabled {
                ("partial", Some("automatic_retry_daemon_unavailable"))
            } else {
                ("partial", Some("refresh_requires_explicit_request"))
            }
        }
        Some("confirming") => ("pending", Some("automatic_retry_confirming")),
        Some("paused") if current_internal_failure_is_fully_paused(job) => {
            ("paused", Some("automatic_retry_paused"))
        }
        Some("paused") => ("partial", Some("automatic_retry_partially_paused")),
        Some("mixed") => ("partial", Some("automatic_retry_partially_paused")),
        _ => match request_state {
            Some("published") if generation_matches && (has_source_failures || retryable) => (
                "partial",
                Some(outcome.unwrap_or("refresh_completed_partially")),
            ),
            Some("published") if generation_matches => ("ready", None),
            Some("admission_pending" | "queued" | "running") => {
                ("pending", Some("core_refresh_pending"))
            }
            Some("failed") => ("unavailable", Some("core_refresh_failed")),
            Some("published") => ("stale", Some("published_generation_mismatch")),
            Some(_) => ("unavailable", Some("refresh_state_unrecognized")),
            None => ("unavailable", Some("refresh_state_missing")),
        },
    };
    compact_json(json!({
        "status": status,
        "reason": reason.clone(),
        "request_state": request_state,
        "request_id": job.get("request_id"),
        "logical_request_id": job.get("logical_request_id"),
        "logical_phase": job.get("logical_phase"),
        "physical_attempt_id": job.get("physical_attempt_id"),
        "physical_attempt_state": job.get("physical_attempt_state"),
        "progress_owner_request_id": job.get("progress_owner_request_id"),
        "progress_owner_attempt_state": job.get("progress_owner_attempt_state"),
        "structured_outcome": job.get("structured_outcome"),
        "automatic_retry": job.get("automatic_retry"),
        "published_generation": published_generation,
        "generation_id": generation_id,
        "generation_matches": generation_matches,
        "outcome": outcome,
        "source_count": job.get("source_count"),
        "certified_source_count": job.get("certified_source_count"),
        "certified_source_bytes": job.get("certified_source_bytes"),
        "scanned_routes": job.get("scanned_routes"),
        "unsupported_routes": job.get("unsupported_routes"),
        "timings_us": job.get("timings_us"),
        "progress": job.get("progress"),
        "trigger": job.get("trigger"),
        "trigger_provenance": job.get("trigger_provenance"),
        "last_error": job.get("last_error"),
        "last_failure": job.get("last_failure"),
        "current": receipt.and_then(|receipt| receipt.get("current")),
        "source_failure_total": receipt
            .and_then(|receipt| receipt.get("source_failure_total")),
        "rejected_record_total": receipt
            .and_then(|receipt| receipt.get("rejected_record_total")),
        "diagnostics": refresh_diagnostics_report(receipt),
    }))
}

fn current_internal_failure_is_fully_paused(job: &Value) -> bool {
    job.get("request_state").and_then(Value::as_str) == Some("failed")
        && job
            .pointer("/structured_outcome/code")
            .and_then(Value::as_str)
            == Some("source_refresh_failed")
        && job
            .pointer("/structured_outcome/class")
            .and_then(Value::as_str)
            == Some("internal")
        && job
            .pointer("/structured_outcome/retryable")
            .and_then(Value::as_bool)
            == Some(false)
}

fn refresh_diagnostics_report(receipt: Option<&Value>) -> Option<Value> {
    let receipt = receipt?;
    let mut source_failures = Vec::new();
    let mut record_rejections = Vec::new();
    for (route_identity, result) in receipt
        .get("route_results")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let Some(fields) = result.as_array() else {
            continue;
        };
        let outcome = fields.first().and_then(Value::as_str);
        if matches!(outcome, Some("s" | "f")) {
            if let Some(failures) = fields.get(4).and_then(Value::as_array) {
                source_failures.extend(
                    failures.iter().filter_map(|failure| {
                        compact_source_failure_report(route_identity, failure)
                    }),
                );
            }
        }
        if outcome == Some("s") {
            if let Some(rejections) = fields.get(6).and_then(Value::as_array) {
                record_rejections.extend(rejections.iter().filter_map(|rejection| {
                    compact_record_rejection_report(route_identity, rejection)
                }));
            }
        }
    }
    Some(compact_json(json!({
        "source_failure_total": receipt.get("source_failure_total"),
        "source_failures_shown": source_failures.len(),
        "source_failures_omitted": receipt.get("source_failures_omitted"),
        "source_failures": source_failures,
        "rejected_record_total": receipt.get("rejected_record_total"),
        "rejection_diagnostics_shown": record_rejections.len(),
        "rejection_diagnostics_omitted": receipt.get("rejection_diagnostics_omitted"),
        "record_rejections": record_rejections,
    })))
}

fn compact_source_failure_report(route_identity: &str, value: &Value) -> Option<Value> {
    let fields = value.as_array().filter(|fields| fields.len() == 6)?;
    Some(json!({
        "route_identity": route_identity,
        "source_identity": fields[0].as_str()?,
        "provider": fields[1].as_str()?,
        "class": match fields[2].as_str()? {
            "u" => "unavailable",
            "c" => "source_changed",
            "r" => "unreadable",
            "i" => "incompatible",
            _ => return None,
        },
        "carried_forward": fields[3].as_bool()?,
        "source_selector": fields[4].as_str()?,
        "detail": fields[5].as_str()?,
    }))
}

fn compact_record_rejection_report(route_identity: &str, value: &Value) -> Option<Value> {
    let fields = value.as_array().filter(|fields| fields.len() == 7)?;
    Some(json!({
        "route_identity": route_identity,
        "source_identity": fields[0].as_str()?,
        "provider": fields[1].as_str()?,
        "source_selector": fields[2].as_str()?,
        "line": fields[3].as_u64()?,
        "payload_type": fields[4].as_str()?,
        "class": match fields[5].as_str()? {
            "m" => "malformed_record",
            "u" => "unsupported_record",
            _ => return None,
        },
        "detail": fields[6].as_str()?,
    }))
}

pub fn current_rejected_record_count(report: &Value) -> u64 {
    report
        .get("refresh")
        .and_then(|refresh| refresh.get("current"))
        .and_then(|current| current.get("current_rejected_records"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn history_epoch_report(lexical: &Value, index: Option<&VerifiedIndex>) -> Value {
    compact_json(json!({
        "name": "self_contained_core",
        "status": lexical.get("status"),
        "reason": lexical.get("reason"),
        "activation_authority": "verified_lexical_generation",
        "lexical_generation_id": index.map(VerifiedIndex::generation_id),
        "generation_path": lexical.get("path"),
    }))
}

fn lexical_report(
    data_root: &Path,
    refresh_job: Option<&Value>,
    current_policy_hash: &str,
    current_policy: Value,
    automatic: bool,
) -> (Value, Option<VerifiedIndex>) {
    let path = data_root.join(SEARCH_DIRECTORY).join(LEXICAL_DIRECTORY);
    let request_state = refresh_job
        .and_then(|job| job.get("request_state"))
        .and_then(Value::as_str);
    let published_generation = refresh_job
        .and_then(|job| job.get("published_generation"))
        .and_then(Value::as_str);
    match super::source_backed_refresh_coordinator::open_verified_index(&path).and_then(|index| {
        index.try_manifest()?;
        Ok(index)
    }) {
        Ok(index) => {
            let Ok(manifest) = index.try_manifest() else {
                unreachable!("verified manifest was just loaded");
            };
            let policy_matches = manifest.policy_schema_hash == current_policy_hash;
            let generation_matches =
                published_generation.map(|generation| generation == index.generation_id());
            let (status, reason) = lexical_state(policy_matches, automatic, request_state);
            let mut value = compact_json(json!({
                "status": status,
                "reason": reason,
                "search_available": true,
                "path": path,
                "generation_id": index.generation_id(),
                "request_state": request_state,
                "published_generation": published_generation,
                "generation_matches": generation_matches,
                "indexed_documents": index.document_count(),
                "certified_sources": manifest.sources.len(),
                "certified_source_bytes": manifest.certified_source_bytes,
                "manifest_version": manifest.manifest_version,
                "identity_version": manifest.identity_version,
                "lexical_schema_version": manifest.lexical_schema_version,
                "lexical_analyzer_version": manifest.lexical_analyzer_version,
                "policy": {
                    "current_hash": current_policy_hash,
                    "current": current_policy,
                    "published_hash": manifest.policy_schema_hash,
                    "matches_current": policy_matches,
                },
            }));
            if reason == Some("generation_upgrade_required") {
                value["upgrade"] = lexical_upgrade_report(
                    Some(ctx_history_index::ActiveGenerationUpgradeScope {
                        estimated_total_sources: manifest.sources.len(),
                        estimated_total_source_bytes: manifest.certified_source_bytes,
                        estimated_total_documents: index.document_count(),
                    }),
                    refresh_job,
                    request_state,
                );
            }
            match ctx_history_index::active_generation_storage_metadata(&path) {
                Ok(Some(storage))
                    if storage.generation_id() == index.generation_id()
                        && storage.logical_bytes() <= MAX_SAFE_PUBLIC_JSON_COUNTER =>
                {
                    value["storage"] = json!(storage.size());
                }
                _ => value["storage_error"] = json!("size_unavailable"),
            }
            (value, Some(index))
        }
        Err(ctx_history_index::IndexError::MissingActiveGenerationPointer) => {
            let (status, reason) = match request_state {
                Some("admission_pending" | "queued" | "running") => {
                    ("pending", "generation_not_published")
                }
                Some("failed") => ("unavailable", "core_refresh_failed"),
                Some("published") => ("unavailable", "published_generation_missing"),
                _ => ("unavailable", "generation_not_published"),
            };
            (
                compact_json(json!({
                    "status": status,
                    "reason": reason,
                    "path": path,
                    "search_available": false,
                    "generation_id": Value::Null,
                    "request_state": request_state,
                    "published_generation": published_generation,
                    "generation_matches": Value::Null,
                    "policy": {
                        "current_hash": current_policy_hash,
                        "current": current_policy,
                        "published_hash": Value::Null,
                        "matches_current": Value::Null,
                    },
                })),
                None,
            )
        }
        Err(error) => {
            let mut value = compact_json(json!({
                "status": "unavailable",
                "search_available": false,
                "reason": "generation_verification_failed",
                "path": path,
                "generation_id": Value::Null,
                "request_state": request_state,
                "published_generation": published_generation,
                "generation_matches": Value::Null,
                "policy": {
                    "current_hash": current_policy_hash,
                    "current": current_policy,
                    "published_hash": Value::Null,
                    "matches_current": Value::Null,
                },
                "last_error": format!("{error:#}"),
            }));
            if ctx_history_index::generation_incompatibility_requires_recovery_rebuild(&error) {
                value["upgrade"] = lexical_upgrade_report(
                    ctx_history_index::active_generation_upgrade_scope(&path),
                    refresh_job,
                    request_state,
                );
            }
            (value, None)
        }
    }
}

fn lexical_state(
    policy_matches: bool,
    automatic: bool,
    request_state: Option<&str>,
) -> (&'static str, Option<&'static str>) {
    if policy_matches {
        return ("ready", None);
    }
    // This is only called after VerifiedIndex has accepted the complete read
    // contract. An incompatible or corrupt index takes the error path above.
    let running = matches!(
        request_state,
        Some("admission_pending" | "queued" | "running")
    );
    (
        if automatic || running {
            "rebuilding"
        } else {
            "awaiting_upgrade"
        },
        Some("generation_upgrade_required"),
    )
}

fn lexical_upgrade_report(
    scope: Option<ctx_history_index::ActiveGenerationUpgradeScope>,
    refresh_job: Option<&Value>,
    request_state: Option<&str>,
) -> Value {
    let rebuilding_active = matches!(
        request_state,
        Some("admission_pending" | "queued" | "running")
    );
    let progress = rebuilding_active
        .then_some(refresh_job)
        .flatten()
        .and_then(|job| job.get("progress"));
    let total_routes_known = progress
        .and_then(|progress| progress.get("total_sources_known"))
        .and_then(Value::as_bool)
        == Some(true);
    let total_routes = total_routes_known
        .then(|| {
            progress
                .and_then(|progress| progress.get("total_sources"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let completed_routes = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("completed_sources"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let processed_bytes = rebuilding_active
        .then(|| {
            progress.and_then(|progress| {
                progress
                    .get("processed_bytes")
                    .or_else(|| progress.get("completed_bytes"))
                    .and_then(Value::as_u64)
            })
        })
        .flatten();
    let processed_sessions = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("processed_sessions"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let processed_messages = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("processed_messages"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let processed_tool_calls = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("processed_tool_calls"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let completed_records = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("completed_records"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let phase = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("phase"))
                .and_then(Value::as_str)
        })
        .flatten();
    let whole_run_stage = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("whole_run_stage"))
                .and_then(Value::as_str)
        })
        .flatten();
    let elapsed_millis = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("elapsed_millis"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let estimated_remaining_millis = rebuilding_active
        .then(|| {
            progress
                .and_then(|progress| progress.get("estimated_remaining_millis"))
                .and_then(Value::as_u64)
        })
        .flatten();
    let (
        estimate_source,
        estimated_total_sources,
        estimated_total_source_bytes,
        estimated_total_documents,
    ) = match scope {
        Some(scope) => (
            "active_generation_manifest",
            Some(scope.estimated_total_sources),
            Some(scope.estimated_total_source_bytes),
            Some(scope.estimated_total_documents),
        ),
        None => ("unavailable", None, None, None),
    };

    let mut value = compact_json(json!({
        "estimate_source": estimate_source,
        "estimated_total_sources": estimated_total_sources,
        "estimated_total_source_bytes": estimated_total_source_bytes,
        "estimated_total_documents": estimated_total_documents,
        "phase": phase,
        "whole_run_stage": whole_run_stage,
        "completed_routes": completed_routes,
        "total_routes": total_routes,
        "processed_bytes": processed_bytes,
        "processed_sessions": processed_sessions,
        "processed_messages": processed_messages,
        "processed_tool_calls": processed_tool_calls,
        "completed_records": completed_records,
        "elapsed_millis": elapsed_millis,
    }));
    if rebuilding_active {
        value["estimated_remaining_millis"] = json!(estimated_remaining_millis);
    }
    value
}

fn catalog_report(generation_id: Option<&str>, index: Option<&VerifiedIndex>) -> Value {
    compact_json(json!({
        "status": if generation_id.is_some() { "ready" } else { "pending" },
        "reason": if generation_id.is_some() { None } else { Some("core_generation_pending") },
        "authority": "automatic_provider_registry",
        "explicit_import_authority": "request_scoped_overlay",
        "persisted_explicit_roots": false,
        "generation_id": generation_id,
        "certified_sources": index.map(VerifiedIndex::certified_source_count),
    }))
}

fn semantic_report(
    data_root: &Path,
    config: &DaemonRuntimeConfig,
    index: Option<&VerifiedIndex>,
) -> Value {
    let enabled = config.semantic_search_enabled();
    let path = source_backed_semantic_vector_path(data_root);
    let Some(index) = index else {
        return compact_json(json!({
            "status": if enabled { "pending" } else { "disabled" },
            "reason": if enabled {
                "lexical_generation_unavailable"
            } else {
                "semantic_disabled"
            },
            "enabled": enabled,
            "config_source": config.semantic_search_source(),
            "builtin_throttling": builtin_throttling_report(config),
            "flat_f32": {
                "status": "unavailable",
                "reason": "lexical_generation_unavailable",
                "path": path,
            },
        }));
    };
    if !path.exists() {
        return compact_json(json!({
            "status": if enabled { "pending" } else { "disabled" },
            "reason": if enabled {
                "flat_f32_projection_missing"
            } else {
                "semantic_disabled"
            },
            "enabled": enabled,
            "config_source": config.semantic_search_source(),
            "builtin_throttling": builtin_throttling_report(config),
            "flat_f32": {
                "status": if enabled { "pending" } else { "disabled" },
                "reason": if enabled {
                    "projection_missing"
                } else {
                    "semantic_disabled"
                },
                "path": path,
                "core_generation_id": index.generation_id(),
            },
        }));
    }

    let contract = match crate::query_adapter::semantic_index_contract_for_selected(
        config.semantic_model_contract(),
    ) {
        Ok(contract) => contract,
        Err(error) => {
            return compact_json(json!({
                "status": "unavailable",
                "reason": "semantic_contract_invalid",
                "enabled": enabled,
                "config_source": config.semantic_search_source(),
                "builtin_throttling": builtin_throttling_report(config),
                "flat_f32": typed_unavailable_with_error(
                    "semantic_contract_invalid",
                    path,
                    error,
                ),
            }));
        }
    };
    let flat_f32 = match SemanticVectorStore::open_read_only(&path, &contract) {
        Ok(Some(store)) => match index.semantic_eligible_event_count() {
            Ok(semantic_documents) => {
                match validate_public_semantic_counter("semantic_documents", semantic_documents) {
                    Ok(semantic_documents) => match store.source_backed_generation_readiness_exact(
                        index.generation_id(),
                        semantic_documents,
                    ) {
                        Ok(SourceBackedGenerationReadiness::Ready {
                            flat_generation,
                            flat_generation_hash,
                            active_events,
                            active_chunks,
                            active_vector_bytes,
                        }) => {
                            let counts = u64::try_from(active_events)
                                .map_err(anyhow::Error::from)
                                .and_then(|projected_documents| {
                                    PublicSemanticDocumentCounts::new(
                                        semantic_documents,
                                        projected_documents,
                                    )
                                });
                            match counts {
                                Ok(counts) => compact_json(json!({
                                    "status": "ready",
                                    "reason": Value::Null,
                                    "path": path,
                                    "core_generation_id": index.generation_id(),
                                    "semantic_documents": counts.semantic_documents,
                                    "projected_documents": counts.projected_documents,
                                    "filtered_documents": counts.filtered_documents,
                                    "flat_generation": flat_generation,
                                    "flat_generation_hash": flat_generation_hash,
                                    "active_events": counts.projected_documents,
                                    "active_chunks": active_chunks,
                                    "active_vector_bytes": active_vector_bytes,
                                })),
                                Err(error) => typed_unavailable_with_error(
                                    "semantic_count_out_of_range",
                                    path,
                                    error,
                                ),
                            }
                        }
                        Ok(SourceBackedGenerationReadiness::ReadyEmpty) => {
                            match PublicSemanticDocumentCounts::new(semantic_documents, 0) {
                                Ok(counts) => compact_json(json!({
                                    "status": "ready",
                                    "reason": Value::Null,
                                    "path": path,
                                    "core_generation_id": index.generation_id(),
                                    "semantic_documents": counts.semantic_documents,
                                    "projected_documents": counts.projected_documents,
                                    "filtered_documents": counts.filtered_documents,
                                    "flat_generation": Value::Null,
                                    "flat_generation_hash": Value::Null,
                                    "active_events": counts.projected_documents,
                                    "active_chunks": 0,
                                    "active_vector_bytes": 0,
                                })),
                                Err(error) => typed_unavailable_with_error(
                                    "semantic_count_out_of_range",
                                    path,
                                    error,
                                ),
                            }
                        }
                        Ok(SourceBackedGenerationReadiness::NotReady) => compact_json(json!({
                            "status": "pending",
                            "reason": "generation_not_acknowledged",
                            "path": path,
                            "core_generation_id": index.generation_id(),
                            "semantic_documents": semantic_documents,
                        })),
                        Err(error) => {
                            typed_unavailable_with_error("flat_f32_status_failed", path, error)
                        }
                    },
                    Err(error) => {
                        typed_unavailable_with_error("semantic_count_out_of_range", path, error)
                    }
                }
            }
            Err(error) => typed_unavailable_with_error("semantic_count_failed", path, error.into()),
        },
        Ok(None) => compact_json(json!({
            "status": "pending",
            "reason": "projection_control_missing",
            "path": path,
            "core_generation_id": index.generation_id(),
        })),
        Err(error) => typed_unavailable_with_error("flat_f32_open_failed", path, error),
    };
    let projection_status = flat_f32
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    compact_json(json!({
        "status": if !enabled {
            "disabled"
        } else {
            projection_status
        },
        "reason": if enabled {
            flat_f32.get("reason").cloned().unwrap_or(Value::Null)
        } else {
            json!("semantic_disabled")
        },
        "enabled": enabled,
        "config_source": config.semantic_search_source(),
        "builtin_throttling": builtin_throttling_report(config),
        "flat_f32": flat_f32,
    }))
}

fn builtin_throttling_report(config: &DaemonRuntimeConfig) -> Value {
    json!({
        "configured": config.semantic_builtin_throttling_configured(),
        "effective": config.semantic_builtin_throttling_effective(),
        "config_source": config.semantic_builtin_throttling_source(),
        "reason": config.semantic_builtin_throttling_reason(),
    })
}

#[cfg(test)]
#[path = "source_status_tests.rs"]
mod tests;

fn typed_unavailable_with_error(
    reason: &'static str,
    path: impl AsRef<Path>,
    error: anyhow::Error,
) -> Value {
    compact_json(json!({
        "status": "unavailable",
        "reason": reason,
        "path": path.as_ref(),
        "last_error": format!("{error:#}"),
    }))
}

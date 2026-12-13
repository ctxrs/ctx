use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use ctx_history_index::VerifiedIndex;
use ctx_history_read_application::HistoryHealthReport;
use serde_json::{json, Value};

use super::MAX_SAFE_PUBLIC_JSON_COUNTER;
use crate::paths_status::daemon_report_with_config;
use crate::{compact_json, composition::DaemonRuntimeConfig};

#[derive(Clone, Copy)]
pub(super) struct PublicSemanticDocumentCounts {
    pub(super) semantic_documents: u64,
    pub(super) projected_documents: u64,
    pub(super) filtered_documents: u64,
}

impl PublicSemanticDocumentCounts {
    pub(super) fn new(semantic_documents: u64, projected_documents: u64) -> Result<Self> {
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

pub(super) fn validate_public_semantic_counter(field: &'static str, value: u64) -> Result<u64> {
    if value > MAX_SAFE_PUBLIC_JSON_COUNTER {
        return Err(anyhow::anyhow!(
            "{field} exceeds maximum {MAX_SAFE_PUBLIC_JSON_COUNTER}"
        ));
    }
    Ok(value)
}

pub(super) struct CachedCoreStatus {
    pub(super) lexical: Value,
    pub(super) indexed_items: u64,
    pub(super) indexed_sessions: u64,
    pub(super) indexed_events: u64,
    pub(super) indexed_sources: u64,
    pub(super) semantic_documents: u64,
    pub(super) archive_sources_only: bool,
    pub(super) health: HistoryHealthReport,
}

pub(super) fn cached_core_status(
    data_root: &Path,
    config: &DaemonRuntimeConfig,
    current_policy: &Value,
    current_policy_hash: &str,
    refresh_job: Option<&Value>,
) -> Option<CachedCoreStatus> {
    // Semantic status still joins generation-owned vector metadata that is
    // not part of this compact IPC contract. Preserve that exact report until
    // a semantic snapshot is available too.
    if !config.daemon.enabled || !crate::persistent_daemon_owner_is_active(data_root) {
        return None;
    }
    let response = crate::daemon_source_refresh_request(
        data_root,
        compact_json(json!({
            "op": "core_status",
            "schema_version": 1,
            "automatic": config.daemon.enabled,
            "current_policy": current_policy,
            "current_policy_hash": current_policy_hash,
            "refresh_job": refresh_job,
        })),
        Duration::from_millis(50),
        2 * 1024 * 1024,
    )
    .ok()
    .flatten()?;
    if response.get("ok").and_then(Value::as_bool) != Some(true)
        || response.get("cached").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    let metadata = response.get("metadata")?;
    let health_value = metadata.get("health")?;
    let providers = health_value
        .get("contributing_agent_histories")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(CachedCoreStatus {
        lexical: response.get("lexical")?.clone(),
        indexed_items: metadata.get("indexed_items")?.as_u64()?,
        indexed_sessions: metadata.get("indexed_sessions")?.as_u64()?,
        indexed_events: metadata.get("indexed_events")?.as_u64()?,
        indexed_sources: metadata.get("indexed_sources")?.as_u64()?,
        semantic_documents: metadata.get("semantic_documents")?.as_u64()?,
        archive_sources_only: metadata
            .get("archive_sources_only")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        health: HistoryHealthReport {
            contributing_agent_histories: providers,
            sessions: health_value.get("sessions")?.as_u64()?,
            messages: health_value.get("messages")?.as_u64()?,
            tool_calls: health_value.get("tool_calls")?.as_u64()?,
            data: ctx_history_read_application::HistoryDataCoverage {
                processed: health_value.get("processed")?.as_u64()?,
                excluded: None,
            },
            ..HistoryHealthReport::default()
        },
    })
}

pub(super) fn refresh_diagnostic_totals(refresh: &Value) -> (u64, u64) {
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

pub(super) fn attach_catch_up_status(report: &mut Value, status: Option<Value>) {
    if let Some(status) = status {
        report["catch_up"] = status;
    }
}

pub(super) fn source_daemon_report(data_root: &Path, config: &DaemonRuntimeConfig) -> Value {
    let mut daemon = daemon_report_with_config(data_root, true, config);
    if let Some(jobs) = daemon.get_mut("jobs").and_then(Value::as_object_mut) {
        jobs.retain(|name, _| matches!(name.as_str(), "core_refresh" | "semantic_index"));
    }
    daemon
}

pub(super) fn catalog_report(generation_id: Option<&str>, index: Option<&VerifiedIndex>) -> Value {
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

pub(super) fn builtin_throttling_report(config: &DaemonRuntimeConfig) -> Value {
    json!({
        "configured": config.semantic_builtin_throttling_configured(),
        "effective": config.semantic_builtin_throttling_effective(),
        "config_source": config.semantic_builtin_throttling_source(),
        "reason": config.semantic_builtin_throttling_reason(),
    })
}

pub(super) fn typed_unavailable_with_error(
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

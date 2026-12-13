use std::path::Path;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::compact_json;

use super::semantic_scan::DaemonSemanticScanCache;

const CORE_STATUS_SCHEMA_VERSION: u64 = 1;

/// Returns the generation metadata already held by the daemon's query cache.
/// The CLI uses this snapshot to avoid reopening the Tantivy generation for a
/// routine status read. Config and product-specific status sections remain
/// owned by the CLI and are merged there.
pub(super) fn handle_core_status(
    data_root: &Path,
    cache: &DaemonSemanticScanCache,
    request: &Value,
) -> Result<Value> {
    if request.get("schema_version").and_then(Value::as_u64) != Some(CORE_STATUS_SCHEMA_VERSION) {
        return Err(anyhow!(
            "daemon core status schema_version must be {CORE_STATUS_SCHEMA_VERSION}"
        ));
    }
    let Some(generation_id) = cache.active_generation_id(data_root)? else {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_STATUS_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "generation_unavailable",
        })));
    };
    let Some(_index) = cache.index_for_generation(data_root, &generation_id)? else {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_STATUS_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "generation_changed",
        })));
    };
    let Some(metadata) = cache.metadata_for_generation(&generation_id) else {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_STATUS_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "generation_changed",
        })));
    };
    let manifest = metadata.manifest;
    let policy_hash = request
        .get("current_policy_hash")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("daemon core status current_policy_hash is missing"))?;
    let current_policy = request
        .get("current_policy")
        .cloned()
        .ok_or_else(|| anyhow!("daemon core status current_policy is missing"))?;
    let automatic = request
        .get("automatic")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let policy_matches = manifest.policy_schema_hash == policy_hash;
    let refresh_job = request.get("refresh_job");
    let request_state = refresh_job.and_then(|job| job.get("request_state"));
    let request_state_str = request_state.and_then(Value::as_str);
    let published_generation = refresh_job.and_then(|job| job.get("published_generation"));
    let published_generation_str = published_generation.and_then(Value::as_str);
    let status = if policy_matches {
        "ready"
    } else if automatic
        || matches!(
            request_state_str,
            Some("admission_pending" | "queued" | "running")
        )
    {
        "rebuilding"
    } else {
        "awaiting_upgrade"
    };
    let reason = (!policy_matches).then_some("generation_upgrade_required");
    if !policy_matches {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_STATUS_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "policy_mismatch",
        })));
    }
    let mut lexical = compact_json(json!({
        "status": status,
        "reason": reason,
        "search_available": true,
        "path": ctx_history_refresh::source_backed_index_root(data_root),
        "generation_id": generation_id,
        "request_state": request_state,
        "published_generation": published_generation,
        "generation_matches": published_generation_str.map(|id| id == generation_id),
        "indexed_documents": metadata.indexed_events,
        "certified_sources": manifest.sources.len(),
        "certified_source_bytes": manifest.certified_source_bytes,
        "manifest_version": manifest.manifest_version,
        "identity_version": manifest.identity_version,
        "lexical_schema_version": manifest.lexical_schema_version,
        "lexical_analyzer_version": manifest.lexical_analyzer_version,
        "policy": {
            "current_hash": policy_hash,
            "current": current_policy,
            "published_hash": manifest.policy_schema_hash,
            "matches_current": policy_matches,
        },
    }));
    if let Ok(Some(storage)) = ctx_history_index::active_generation_storage_metadata(
        &ctx_history_refresh::source_backed_index_root(data_root),
    ) {
        if storage.generation_id() != generation_id || storage.logical_bytes() > (1_u64 << 53) - 1 {
            lexical["storage_error"] = json!("size_unavailable");
        } else {
            lexical["storage"] = json!(storage.size());
        }
    } else {
        lexical["storage_error"] = json!("size_unavailable");
    }
    let health = json!({
        "contributing_agent_histories": manifest.sources.iter()
            .filter(|source| source.counts().indexed_documents > 0)
            .map(|source| source.observation().source().provider().to_owned())
            .collect::<std::collections::BTreeSet<_>>(),
        "sessions": metadata.indexed_sessions,
        "messages": metadata.indexed_messages,
        "tool_calls": metadata.indexed_tool_calls,
        "processed": manifest.certified_source_bytes,
    });
    Ok(compact_json(json!({
        "ok": true,
        "cached": true,
        "schema_version": CORE_STATUS_SCHEMA_VERSION,
        "generation_id": generation_id,
        "lexical": lexical,
        "metadata": {
            "indexed_items": metadata.indexed_events,
            "indexed_sessions": metadata.indexed_sessions,
            "indexed_events": metadata.indexed_events,
            "indexed_sources": metadata.certified_sources,
            "semantic_documents": metadata.semantic_documents,
            "archive_sources_only": metadata.archive_sources_only,
            "health": health,
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctx_history_core::{
        derive_event_id, derive_session_id, AgentScope, CertifiedSource, CoreRecord,
        EventIdentityInput, EventRole, EventType, NativeItemKey, NativeSessionKey,
        ScannedSourceCounts, SessionIdentityInput, SourceAnchor, SourceKey, SourceObservation,
        TypedKey,
    };
    use ctx_history_index::{GenerationWriter, WriterOptions};

    fn publish_populated_generation(temp: &tempfile::TempDir) {
        let source = SourceKey::derive(
            "codex",
            "codex_session_jsonl",
            "session",
            1,
            SourceAnchor::CatalogLineage([11; 32]),
        )
        .unwrap();
        let native_session_key =
            NativeSessionKey::native_id("session", TypedKey::utf8("status-session").unwrap())
                .unwrap();
        let session_id = derive_session_id(SessionIdentityInput {
            source: &source,
            logical_session_kind: "thread",
            native_session_key: &native_session_key,
        })
        .unwrap();
        let native_item_key = NativeItemKey::native_id("message", TypedKey::U64(1)).unwrap();
        let event_id = derive_event_id(EventIdentityInput {
            source: &source,
            session_id,
            logical_item_kind: "message",
            native_item_key: &native_item_key,
            subrecord_selector: None,
        })
        .unwrap();
        let mut record = CoreRecord::new_selected(
            event_id,
            session_id,
            source.clone(),
            1,
            EventType::Message.as_str(),
            "daemon-core-status-test-v1",
            "status needle",
        )
        .unwrap();
        record.provider_session_id = Some("status-session".to_owned());
        record.native_event_id = Some(TypedKey::U64(1));
        record.occurred_at_unix_ms = Some(1);
        record.role = Some(EventRole::User.as_str().to_owned());
        record.agent_scope = Some(AgentScope::Primary);
        record.validate_contract().unwrap();

        let root = ctx_history_refresh::source_backed_index_root(temp.path());
        let mut writer = GenerationWriter::open(root, WriterOptions::default())
            .unwrap()
            .into_writer()
            .unwrap();
        writer.begin_source(source.clone()).unwrap();
        writer.add_core_record(record).unwrap();
        let observation = SourceObservation::new(source, "fixture-v1", vec![1]).unwrap();
        writer
            .certify_source(
                CertifiedSource::certify(
                    observation.clone(),
                    observation,
                    "daemon-core-status-test-parser-v1",
                    [4; 32],
                    ScannedSourceCounts {
                        complete_records: 1,
                        retained_records: 1,
                        indexed_documents: 1,
                        certified_bytes: 64,
                        ..ScannedSourceCounts::default()
                    },
                )
                .unwrap(),
            )
            .unwrap();
        writer.commit(|_| true).unwrap();
    }

    #[test]
    fn missing_generation_falls_back_without_opening_a_foreground_index() {
        let temp = tempfile::tempdir().unwrap();
        let response = handle_core_status(
            temp.path(),
            &DaemonSemanticScanCache::default(),
            &json!({
                "schema_version": CORE_STATUS_SCHEMA_VERSION,
                "automatic": true,
                "current_policy": {},
                "current_policy_hash": "test",
            }),
        )
        .unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["fallback_local"], true);
        assert_eq!(response["reason"], "generation_unavailable");
    }

    #[test]
    fn incompatible_schema_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let error = handle_core_status(
            temp.path(),
            &DaemonSemanticScanCache::default(),
            &json!({"schema_version": CORE_STATUS_SCHEMA_VERSION + 1}),
        )
        .expect_err("schema mismatch must fail closed");
        assert!(error.to_string().contains("schema_version"));
    }

    #[test]
    fn published_generation_is_served_from_the_daemon_cache() {
        let temp = tempfile::tempdir().unwrap();
        let root = ctx_history_refresh::source_backed_index_root(temp.path());
        let publication = GenerationWriter::open(root, WriterOptions::default())
            .unwrap()
            .into_writer()
            .unwrap()
            .commit(|_| true)
            .unwrap();
        let verified = ctx_history_index::VerifiedIndex::open_pinned_for_query(
            ctx_history_refresh::source_backed_index_root(temp.path()),
        )
        .unwrap();
        let manifest = verified.try_manifest().unwrap();
        let response = handle_core_status(
            temp.path(),
            &DaemonSemanticScanCache::default(),
            &json!({
                "schema_version": CORE_STATUS_SCHEMA_VERSION,
                "automatic": true,
                "current_policy": {},
                "current_policy_hash": manifest.policy_schema_hash,
                "refresh_job": {
                    "request_state": "published",
                    "published_generation": publication.generation_id,
                },
            }),
        )
        .unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["cached"], true);
        assert_eq!(response["generation_id"], publication.generation_id);
        assert_eq!(response["metadata"]["indexed_items"], 0);
        assert_eq!(response["lexical"]["request_state"], "published");
        assert_eq!(
            response["lexical"]["published_generation"],
            publication.generation_id
        );
        assert_eq!(response["lexical"]["generation_matches"], true);
    }

    #[test]
    fn populated_generation_status_counts_are_cached_and_consistent() {
        let temp = tempfile::tempdir().unwrap();
        publish_populated_generation(&temp);
        let verified = ctx_history_index::VerifiedIndex::open_pinned_for_query(
            ctx_history_refresh::source_backed_index_root(temp.path()),
        )
        .unwrap();
        let manifest = verified.try_manifest().unwrap();
        let request = json!({
            "schema_version": CORE_STATUS_SCHEMA_VERSION,
            "automatic": true,
            "current_policy": {},
            "current_policy_hash": manifest.policy_schema_hash,
        });
        let cache = DaemonSemanticScanCache::default();
        let first = handle_core_status(temp.path(), &cache, &request).unwrap();
        let second = handle_core_status(temp.path(), &cache, &request).unwrap();
        for response in [&first, &second] {
            assert_eq!(response["ok"], true);
            assert_eq!(response["metadata"]["indexed_items"], 1);
            assert_eq!(response["metadata"]["indexed_sessions"], 1);
            assert_eq!(response["metadata"]["indexed_events"], 1);
            assert_eq!(response["metadata"]["health"]["sessions"], 1);
            assert_eq!(response["metadata"]["health"]["messages"], 1);
            assert_eq!(response["metadata"]["health"]["tool_calls"], 0);
        }
        assert_eq!(first, second);
    }
}

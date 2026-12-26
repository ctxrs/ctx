use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::{anyhow, Result};
use ctx_history_index::{
    active_generation_has_previous_from_pointer, active_generation_id_from_pointer,
    CompiledSearchFilter, EventSearchFilters, SemanticFilterProjection, VerifiedIndex,
};
use ctx_history_refresh::source_backed_index_root;
use ctx_semantic_index::{SemanticNotReady, SemanticQueryPin};
use ctx_semantic_model::SemanticModelContract;
use serde_json::{json, Value};

use crate::{compact_json, daemon_worker::semantic_index_contract};

const MAX_CACHED_PROJECTIONS: usize = 8;
const MAX_SCAN_EMBEDDINGS: usize = 32;
const MAX_SCAN_CANDIDATE_LIMIT: usize = 4_096;

#[derive(Default)]
pub(crate) struct DaemonSemanticScanCache {
    state: Mutex<Option<CachedGenerationState>>,
}

struct CachedGenerationState {
    core_generation_id: String,
    index: Arc<VerifiedIndex>,
    projections: Vec<(EventSearchFilters, Arc<SemanticFilterProjection>)>,
    indexed_sessions: u64,
    indexed_events: u64,
    indexed_messages: u64,
    indexed_tool_calls: u64,
    semantic_documents: u64,
    certified_sources: usize,
    archive_provenance_required: bool,
    archive_sources_only: bool,
    manifest: Arc<ctx_history_index::GenerationManifest>,
}

#[derive(Clone)]
pub(super) struct CachedGenerationMetadata {
    pub(super) indexed_sessions: u64,
    pub(super) indexed_events: u64,
    pub(super) indexed_messages: u64,
    pub(super) indexed_tool_calls: u64,
    pub(super) semantic_documents: u64,
    pub(super) certified_sources: usize,
    pub(super) archive_provenance_required: bool,
    pub(super) archive_sources_only: bool,
    pub(super) manifest: Arc<ctx_history_index::GenerationManifest>,
}

impl DaemonSemanticScanCache {
    #[cfg(test)]
    fn cached_generation_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|state| state.core_generation_id.clone())
    }

    pub(crate) fn evict_stale(&self, data_root: &Path) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(state) = guard.as_ref() else {
            return;
        };
        // A missing or unreadable pointer also makes the cache disposable.
        let active = self.active_generation_id(data_root).ok().flatten();
        if active.as_ref() != Some(&state.core_generation_id) {
            *guard = None;
        }
    }

    pub(super) fn index_for_generation(
        &self,
        data_root: &Path,
        core_generation_id: &str,
    ) -> Result<Option<Arc<VerifiedIndex>>> {
        {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = guard
                .as_ref()
                .filter(|state| state.core_generation_id == core_generation_id)
            {
                return Ok(Some(Arc::clone(&state.index)));
            }
        }
        let index_root = source_backed_index_root(data_root);
        let Ok(opened) = VerifiedIndex::open_pinned_for_query(&index_root) else {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = None;
            return Ok(None);
        };
        if opened.generation_id() != core_generation_id {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .as_ref()
                .is_some_and(|state| state.core_generation_id != opened.generation_id())
            {
                *guard = None;
            }
            return Ok(None);
        }
        let index = Arc::new(opened);
        let manifest = index.try_manifest()?;
        let metadata =
            CachedGenerationMetadata {
                indexed_sessions: index.session_count()?,
                indexed_events: index.document_count(),
                indexed_messages: index.event_type_count("message")?,
                indexed_tool_calls: index.event_type_count("tool_call")?,
                semantic_documents: index.semantic_eligible_event_count()?,
                certified_sources: manifest.sources.len(),
                archive_provenance_required: manifest.sources.iter().any(|source| {
                    source.observation().source().source_format() == "ctx_archive_v1"
                }),
                archive_sources_only: manifest.sources.iter().all(|source| {
                    source.observation().source().source_format() == "ctx_archive_v1"
                }),
                manifest: Arc::new(manifest.clone()),
            };
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard
            .as_ref()
            .filter(|state| state.core_generation_id == core_generation_id)
        {
            return Ok(Some(Arc::clone(&state.index)));
        }
        // A refresh may have finished and evicted this generation while we
        // built its metadata. Check under the same lock before repopulating.
        if self.active_generation_id(data_root)?.as_deref() != Some(core_generation_id) {
            return Ok(None);
        }
        *guard = Some(CachedGenerationState {
            core_generation_id: core_generation_id.to_owned(),
            index: Arc::clone(&index),
            projections: Vec::new(),
            indexed_sessions: metadata.indexed_sessions,
            indexed_events: metadata.indexed_events,
            indexed_messages: metadata.indexed_messages,
            indexed_tool_calls: metadata.indexed_tool_calls,
            semantic_documents: metadata.semantic_documents,
            certified_sources: metadata.certified_sources,
            archive_provenance_required: metadata.archive_provenance_required,
            archive_sources_only: metadata.archive_sources_only,
            manifest: Arc::clone(&metadata.manifest),
        });
        Ok(Some(index))
    }

    pub(super) fn active_generation_id(&self, data_root: &Path) -> Result<Option<String>> {
        Ok(active_generation_id_from_pointer(
            &source_backed_index_root(data_root),
        )?)
    }

    pub(super) fn retained_peer_available(&self, data_root: &Path) -> Result<bool> {
        Ok(active_generation_has_previous_from_pointer(
            &source_backed_index_root(data_root),
        )?)
    }

    pub(super) fn metadata_for_generation(
        &self,
        core_generation_id: &str,
    ) -> Option<CachedGenerationMetadata> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = guard
            .as_ref()
            .filter(|state| state.core_generation_id == core_generation_id)?;
        Some(CachedGenerationMetadata {
            indexed_sessions: state.indexed_sessions,
            indexed_events: state.indexed_events,
            indexed_messages: state.indexed_messages,
            indexed_tool_calls: state.indexed_tool_calls,
            semantic_documents: state.semantic_documents,
            certified_sources: state.certified_sources,
            archive_provenance_required: state.archive_provenance_required,
            archive_sources_only: state.archive_sources_only,
            manifest: Arc::clone(&state.manifest),
        })
    }

    fn filter_projection(
        &self,
        index: &VerifiedIndex,
        filter: &CompiledSearchFilter,
    ) -> Result<Arc<SemanticFilterProjection>> {
        let generation_id = index.generation_id();
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = guard
                .as_mut()
                .filter(|state| state.core_generation_id == generation_id)
            {
                if let Some(pos) = state
                    .projections
                    .iter()
                    .position(|(cached_filter, _)| cached_filter == filter.filters())
                {
                    let (cached_filter, projection) = state.projections.remove(pos);
                    let result = Arc::clone(&projection);
                    state.projections.push((cached_filter, projection));
                    return Ok(result);
                }
            }
        }
        let projection = Arc::new(index.semantic_filter_projection(filter)?);
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard
            .as_mut()
            .filter(|state| state.core_generation_id == generation_id)
        {
            if let Some(pos) = state
                .projections
                .iter()
                .position(|(cached_filter, _)| cached_filter == filter.filters())
            {
                state.projections.remove(pos);
            } else if state.projections.len() >= MAX_CACHED_PROJECTIONS {
                state.projections.remove(0);
            }
            state
                .projections
                .push((filter.filters().clone(), Arc::clone(&projection)));
        }
        Ok(projection)
    }
}

pub(super) fn handle_scan_generation(
    data_root: &Path,
    cache: &DaemonSemanticScanCache,
    contract: &SemanticModelContract,
    schema_version: u64,
    request: &Value,
) -> Result<Value> {
    let core_generation_id = request
        .get("core_generation_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("daemon scan_generation request missing core_generation_id"))?;
    let candidate_limit = request
        .get("candidate_limit")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| anyhow!("daemon scan_generation request missing candidate_limit"))?;
    if candidate_limit == 0 || candidate_limit > MAX_SCAN_CANDIDATE_LIMIT {
        return Err(anyhow!(
            "daemon scan_generation candidate_limit must be between 1 and {MAX_SCAN_CANDIDATE_LIMIT}"
        ));
    }
    let embeddings = decode_embeddings_hex(request, contract.dimensions())?;
    let filters_value = request
        .get("filter")
        .ok_or_else(|| anyhow!("daemon scan_generation request missing filter"))?;
    let filters: EventSearchFilters = serde_json::from_value(filters_value.clone())
        .map_err(|error| anyhow!("invalid daemon scan_generation filter: {error}"))?;
    let compiled_filter = CompiledSearchFilter::compile(filters)?;

    let Some(index) = cache.index_for_generation(data_root, core_generation_id)? else {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": schema_version,
            "fallback_local": true,
            "error": "daemon active Core generation does not match requested generation",
        })));
    };

    let index_contract = semantic_index_contract(contract)?;
    let pin = match SemanticQueryPin::preflight(&index, data_root, &index_contract) {
        Ok(pin) => pin,
        Err(error) => {
            if let Some(not_ready) = error.downcast_ref::<SemanticNotReady>() {
                return Ok(compact_json(json!({
                    "ok": false,
                    "schema_version": schema_version,
                    "not_ready": {
                        "code": not_ready.code(),
                        "detail": not_ready.detail(),
                        "retryable": not_ready.retryable(),
                    },
                    "error": not_ready.to_string(),
                })));
            }
            return Err(error);
        }
    };

    let projection = cache.filter_projection(&index, &compiled_filter)?;
    let (hits, diagnostics) =
        match pin.scan_hits_with_projection(&index, &projection, &embeddings, candidate_limit) {
            Ok(result) => result,
            Err(error) => {
                if let Some(not_ready) = error.downcast_ref::<SemanticNotReady>() {
                    return Ok(compact_json(json!({
                        "ok": false,
                        "schema_version": schema_version,
                        "not_ready": {
                            "code": not_ready.code(),
                            "detail": not_ready.detail(),
                            "retryable": not_ready.retryable(),
                        },
                        "error": not_ready.to_string(),
                    })));
                }
                return Err(error);
            }
        };

    Ok(compact_json(json!({
        "ok": true,
        "schema_version": schema_version,
        "model_key": contract.model_key(),
        "model_contract_fingerprint": contract.fingerprint(),
        "executor_route_identity": contract.executor_route_identity(),
        "hits": hits,
        "diagnostics": diagnostics,
    })))
}

fn decode_embeddings_hex(request: &Value, expected_dimensions: usize) -> Result<Vec<Vec<f32>>> {
    let encoded = request
        .get("embeddings_hex")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("daemon scan_generation request missing embeddings_hex"))?;
    if encoded.is_empty() || encoded.len() > MAX_SCAN_EMBEDDINGS {
        return Err(anyhow!(
            "daemon scan_generation embeddings_hex count must be between 1 and {MAX_SCAN_EMBEDDINGS}"
        ));
    }
    let expected_hex_len = expected_dimensions
        .checked_mul(8)
        .ok_or_else(|| anyhow!("embedding dimension length overflow"))?;
    let mut embeddings = Vec::with_capacity(encoded.len());
    for item in encoded {
        let hex = item
            .as_str()
            .ok_or_else(|| anyhow!("daemon scan_generation embedding must be a hex string"))?;
        if hex.len() != expected_hex_len {
            return Err(anyhow!(
                "daemon scan_generation embedding length {} does not match expected {}",
                hex.len(),
                expected_hex_len
            ));
        }
        let bytes = hex.as_bytes();
        let mut vector = Vec::with_capacity(expected_dimensions);
        for chunk in bytes.chunks_exact(8) {
            let b0 = hex_byte(chunk[0], chunk[1])?;
            let b1 = hex_byte(chunk[2], chunk[3])?;
            let b2 = hex_byte(chunk[4], chunk[5])?;
            let b3 = hex_byte(chunk[6], chunk[7])?;
            let value = f32::from_le_bytes([b0, b1, b2, b3]);
            if !value.is_finite() {
                return Err(anyhow!(
                    "daemon scan_generation embedding contains non-finite value"
                ));
            }
            vector.push(value);
        }
        embeddings.push(vector);
    }
    Ok(embeddings)
}

fn hex_byte(high: u8, low: u8) -> Result<u8> {
    Ok((hex_nibble(high)? << 4) | hex_nibble(low)?)
}

fn hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(anyhow!(
            "invalid hex digit in daemon scan_generation embedding"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_service::{
        ctx_authenticated_request_handler, DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
    };
    use ctx_history_core::{
        derive_event_id, derive_session_id, AgentScope, CertifiedSource, CoreActivity, CoreRecord,
        EventIdentityInput, LiteralFactKind, NativeItemKey, NativeSessionKey, ProviderDeclaredFact,
        ScannedSourceCounts, SessionIdentityInput, SourceAnchor, SourceKey, SourceObservation,
        TypedKey, CORE_ACTIVITY_REVISION,
    };
    use ctx_history_index::{GenerationWriter, WriterOptions};
    use ctx_semantic_index::{
        source_backed_semantic_vector_path, SemanticBatchEmbedder, SemanticChunkDocument,
        SemanticScanHit, SemanticVectorStore, SourceBackedSemanticDocumentBuilder,
    };
    use ctx_semantic_model::{semantic_model_contract, SharedSemanticRuntime};

    struct FixedUnitEmbedder(usize);

    impl SemanticBatchEmbedder for FixedUnitEmbedder {
        fn document_fits(&mut self, _text: &str) -> Result<bool> {
            Ok(true)
        }

        fn embed_chunks(&mut self, chunks: &[SemanticChunkDocument]) -> Result<Vec<Vec<f32>>> {
            Ok(chunks
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; self.0];
                    let a = (idx as f32) + 1.0;
                    let b = 2.0_f32;
                    let norm = (a * a + b * b).sqrt();
                    v[0] = a / norm;
                    v[1] = b / norm;
                    v
                })
                .collect())
        }
    }

    fn encode_f32_le_hex(values: &[f32]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut output = String::with_capacity(values.len() * 8);
        for value in values {
            for byte in value.to_le_bytes() {
                output.push(char::from(HEX[usize::from(byte >> 4)]));
                output.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
        output
    }

    fn publish_generation(data_root: &Path, bodies: &[(&str, &str)]) -> Result<VerifiedIndex> {
        let index_root = source_backed_index_root(data_root);
        let source = SourceKey::derive(
            "codex",
            "codex_session_jsonl",
            "session",
            1,
            SourceAnchor::provider_native("session-file", TypedKey::utf8("daemon-scan.jsonl")?)?,
        )?;
        let session_id = derive_session_id(SessionIdentityInput {
            source: &source,
            logical_session_kind: "thread",
            native_session_key: &NativeSessionKey::native_id(
                "session",
                TypedKey::utf8("daemon-scan-session")?,
            )?,
        })?;
        let mut writer = GenerationWriter::open(&index_root, WriterOptions::default())?
            .into_writer()
            .map_err(|recovery| anyhow!("unexpected recovery: {}", recovery.detail()))?;
        writer.begin_source(source.clone())?;
        for (idx, (workspace, body)) in bodies.iter().enumerate() {
            let seq = (idx + 1) as u64;
            let event_id = derive_event_id(EventIdentityInput {
                source: &source,
                session_id,
                logical_item_kind: "message",
                native_item_key: &NativeItemKey::native_id("message", TypedKey::U64(seq))?,
                subrecord_selector: None,
            })?;
            let mut record = CoreRecord::new_selected(
                event_id,
                session_id,
                source.clone(),
                seq,
                "message",
                "test-v1",
                (*body).to_owned(),
            )?;
            record.role = Some("user".to_owned());
            record.agent_scope = Some(AgentScope::Primary);
            record.content.activity = Some(CoreActivity {
                revision: CORE_ACTIVITY_REVISION,
                provider_call_id: None,
                invocation: None,
                result: None,
                facts: vec![ProviderDeclaredFact {
                    kind: LiteralFactKind::Workspace,
                    value: (*workspace).to_owned(),
                }],
            });
            writer.add_core_record(record)?;
        }
        let obs = SourceObservation::new(
            source.clone(),
            "daemon-scan".to_owned(),
            bodies.len().to_le_bytes().to_vec(),
        )?;
        let count = bodies.len() as u64;
        writer.certify_source(CertifiedSource::certify(
            obs.clone(),
            obs,
            "test-parser-v1",
            [u8::try_from(count)?; 32],
            ScannedSourceCounts {
                complete_records: count,
                retained_records: count,
                indexed_documents: count,
                certified_bytes: count * 40,
                ..ScannedSourceCounts::default()
            },
        )?)?;
        writer.commit(|_| true)?;
        let index = VerifiedIndex::open_pinned(&index_root)?;
        let contract = ctx_semantic_index::semantic_model_contract();
        let mut store =
            SemanticVectorStore::open(&source_backed_semantic_vector_path(data_root), contract)?;
        let mut builder = SourceBackedSemanticDocumentBuilder::new(&index);
        let mut embedder = FixedUnitEmbedder(contract.dimensions());
        let outcome = store.reconcile_source_backed_index_with_checkpoint(
            &index,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
        )?;
        assert!(outcome.ready());
        Ok(index)
    }

    #[test]
    fn daemon_scan_generation_matches_local_search_and_tracks_generation_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let index_v1 = publish_generation(
            temp.path(),
            &[
                ("/ws/alpha", "first alpha query document"),
                ("/ws/beta", "second beta query document"),
            ],
        )?;
        let contract = semantic_model_contract();
        let mut query = vec![0.0_f32; contract.dimensions()];
        query[0] = 0.6;
        query[1] = 0.8;

        let wakeup = Arc::new(crate::daemon_wakeup::DaemonWakeup::default());
        let source_refresh = Arc::new(crate::source_backed_refresh_adapter::refresh_engine(
            &crate::test_support::CONFIG,
        ));
        let handler = ctx_authenticated_request_handler(
            temp.path(),
            SharedSemanticRuntime::default(),
            source_refresh,
            wakeup,
            &crate::test_support::CONFIG,
        );

        let filter = EventSearchFilters {
            workspace: Some("/ws/alpha".to_owned()),
            ..EventSearchFilters::default()
        };
        let compiled = CompiledSearchFilter::compile(filter.clone())?;
        let index_contract = semantic_index_contract(contract)?;
        let mut local_pin = SemanticQueryPin::preflight(&index_v1, temp.path(), &index_contract)?;
        let (local_candidates, local_diag) =
            local_pin.search(&index_v1, &compiled, std::slice::from_ref(&query), 10)?;

        let request = compact_json(json!({
            "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
            "op": "scan_generation",
            "model_key": contract.model_key(),
            "model_contract_fingerprint": contract.fingerprint(),
            "executor_route_identity": contract.executor_route_identity(),
            "core_generation_id": index_v1.generation_id(),
            "candidate_limit": 10,
            "filter": serde_json::to_value(&filter)?,
            "embeddings_hex": [encode_f32_le_hex(&query)],
        }));

        for _ in 0..2 {
            let response = handler.semantic_query_response(&request);
            assert_eq!(response["ok"], true, "response: {response}");
            let hits: Vec<SemanticScanHit> = serde_json::from_value(response["hits"].clone())?;
            let hydrated = local_pin.hydrate_scan_hits(&index_v1, hits, 1, 10)?;
            assert_eq!(hydrated.len(), local_candidates.len());
            assert_eq!(
                hydrated[0].event.event_id,
                local_candidates[0].event.event_id
            );
            assert_eq!(
                hydrated[0].score.to_bits(),
                local_candidates[0].score.to_bits()
            );
            assert_eq!(
                response["diagnostics"]["events_scored"],
                local_diag["events_scored"]
            );
            assert_eq!(
                response["diagnostics"]["chunks_scanned"],
                local_diag["chunks_scanned"]
            );
        }

        // Stale/mismatched generation requests fall back cleanly to local.
        let stale_request = compact_json(json!({
            "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
            "op": "scan_generation",
            "model_key": contract.model_key(),
            "model_contract_fingerprint": contract.fingerprint(),
            "executor_route_identity": contract.executor_route_identity(),
            "core_generation_id": "0".repeat(64),
            "candidate_limit": 10,
            "filter": serde_json::to_value(&filter)?,
            "embeddings_hex": [encode_f32_le_hex(&query)],
        }));
        let stale_response = handler.semantic_query_response(&stale_request);
        assert_eq!(stale_response["ok"], false);
        assert_eq!(stale_response["fallback_local"], true);

        // Publish generation v2 and verify daemon cache invalidates and sees the new event.
        let index_v2 = publish_generation(
            temp.path(),
            &[
                ("/ws/alpha", "first alpha query document"),
                ("/ws/beta", "second beta query document"),
                ("/ws/alpha", "third alpha query document"),
            ],
        )?;
        assert_ne!(index_v1.generation_id(), index_v2.generation_id());
        let v2_request = compact_json(json!({
            "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
            "op": "scan_generation",
            "model_key": contract.model_key(),
            "model_contract_fingerprint": contract.fingerprint(),
            "executor_route_identity": contract.executor_route_identity(),
            "core_generation_id": index_v2.generation_id(),
            "candidate_limit": 10,
            "filter": serde_json::to_value(&filter)?,
            "embeddings_hex": [encode_f32_le_hex(&query)],
        }));
        let v2_response = handler.semantic_query_response(&v2_request);
        assert_eq!(v2_response["ok"], true, "response: {v2_response}");
        assert_eq!(v2_response["diagnostics"]["events_scored"], 2);
        Ok(())
    }

    #[test]
    fn daemon_scan_generation_rejects_v1_unknown_filters_and_out_of_bounds_requests() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let index = publish_generation(temp.path(), &[("/ws/alpha", "alpha document")])?;
        let contract = semantic_model_contract();
        let mut query = vec![0.0_f32; contract.dimensions()];
        query[0] = 1.0;

        let wakeup = Arc::new(crate::daemon_wakeup::DaemonWakeup::default());
        let source_refresh = Arc::new(crate::source_backed_refresh_adapter::refresh_engine(
            &crate::test_support::CONFIG,
        ));
        let handler = ctx_authenticated_request_handler(
            temp.path(),
            SharedSemanticRuntime::default(),
            source_refresh,
            wakeup,
            &crate::test_support::CONFIG,
        );

        // V1 schema_version must be rejected for scan_generation even on builtin contract.
        let v1_request = compact_json(json!({
            "schema_version": 1,
            "op": "scan_generation",
            "model_key": contract.model_key(),
            "core_generation_id": index.generation_id(),
            "candidate_limit": 10,
            "filter": serde_json::to_value(EventSearchFilters::default())?,
            "embeddings_hex": [encode_f32_le_hex(&query)],
        }));
        let v1_response = handler.semantic_query_response(&v1_request);
        assert_eq!(v1_response["ok"], false);
        assert!(v1_response["error"]
            .as_str()
            .is_some_and(|err| err.contains("schema_version must be 2")));

        // Missing model_contract_fingerprint on scan_generation must be rejected.
        let missing_fp_request = compact_json(json!({
            "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
            "op": "scan_generation",
            "model_key": contract.model_key(),
            "executor_route_identity": contract.executor_route_identity(),
            "core_generation_id": index.generation_id(),
            "candidate_limit": 10,
            "filter": serde_json::to_value(EventSearchFilters::default())?,
            "embeddings_hex": [encode_f32_le_hex(&query)],
        }));
        let missing_fp_response = handler.semantic_query_response(&missing_fp_request);
        assert_eq!(missing_fp_response["ok"], false);
        assert!(missing_fp_response["error"]
            .as_str()
            .is_some_and(|err| err.contains("model contract fingerprint mismatch")));

        // Unknown top-level filter field must fail deserialization (deny_unknown_fields).
        let mut unknown_filter = serde_json::to_value(EventSearchFilters::default())?;
        unknown_filter
            .as_object_mut()
            .expect("filter object")
            .insert("future_filter_flag".to_owned(), json!(true));
        let unknown_filter_request = compact_json(json!({
            "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
            "op": "scan_generation",
            "model_key": contract.model_key(),
            "model_contract_fingerprint": contract.fingerprint(),
            "executor_route_identity": contract.executor_route_identity(),
            "core_generation_id": index.generation_id(),
            "candidate_limit": 10,
            "filter": unknown_filter,
            "embeddings_hex": [encode_f32_le_hex(&query)],
        }));
        let unknown_filter_response = handler.semantic_query_response(&unknown_filter_request);
        assert_eq!(unknown_filter_response["ok"], false);
        assert!(unknown_filter_response["error"]
            .as_str()
            .is_some_and(|err| err.contains("unknown field")));

        // Unknown field inside exclude_session_tree must also fail deserialization.
        let mut unknown_tree_filter = serde_json::to_value(EventSearchFilters::default())?;
        unknown_tree_filter["exclude_session_tree"] = json!({
            "session_ids": [],
            "extra_tree_field": 1,
        });
        let unknown_tree_request = compact_json(json!({
            "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
            "op": "scan_generation",
            "model_key": contract.model_key(),
            "model_contract_fingerprint": contract.fingerprint(),
            "executor_route_identity": contract.executor_route_identity(),
            "core_generation_id": index.generation_id(),
            "candidate_limit": 10,
            "filter": unknown_tree_filter,
            "embeddings_hex": [encode_f32_le_hex(&query)],
        }));
        let unknown_tree_response = handler.semantic_query_response(&unknown_tree_request);
        assert_eq!(unknown_tree_response["ok"], false);
        assert!(unknown_tree_response["error"]
            .as_str()
            .is_some_and(|err| err.contains("unknown field")));

        // Out-of-bounds candidate_limit (0 and 4097) rejected before decoding hex or opening index.
        for bad_limit in [0_usize, MAX_SCAN_CANDIDATE_LIMIT + 1] {
            let bad_limit_request = compact_json(json!({
                "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                "op": "scan_generation",
                "model_key": contract.model_key(),
                "model_contract_fingerprint": contract.fingerprint(),
                "executor_route_identity": contract.executor_route_identity(),
                "core_generation_id": index.generation_id(),
                "candidate_limit": bad_limit,
                "filter": serde_json::to_value(EventSearchFilters::default())?,
                "embeddings_hex": ["not-valid-hex"],
            }));
            let response = handler.semantic_query_response(&bad_limit_request);
            assert_eq!(response["ok"], false);
            assert!(response["error"]
                .as_str()
                .is_some_and(|err| err.contains("candidate_limit must be between 1 and 4096")));
        }

        // Out-of-bounds embeddings_hex count (0 and 33) rejected before decoding hex entries.
        for bad_embeddings in [vec![], vec!["not-valid-hex"; MAX_SCAN_EMBEDDINGS + 1]] {
            let bad_emb_request = compact_json(json!({
                "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                "op": "scan_generation",
                "model_key": contract.model_key(),
                "model_contract_fingerprint": contract.fingerprint(),
                "executor_route_identity": contract.executor_route_identity(),
                "core_generation_id": index.generation_id(),
                "candidate_limit": 10,
                "filter": serde_json::to_value(EventSearchFilters::default())?,
                "embeddings_hex": bad_embeddings,
            }));
            let response = handler.semantic_query_response(&bad_emb_request);
            assert_eq!(response["ok"], false);
            assert!(response["error"]
                .as_str()
                .is_some_and(|err| err.contains("embeddings_hex count must be between 1 and 32")));
        }
        Ok(())
    }

    #[test]
    fn idle_cache_releases_old_generation_without_invalidating_active_reader() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let cache = DaemonSemanticScanCache::default();
        let docs = [
            ("/ws/alpha", "first doc"),
            ("/ws/beta", "second doc"),
            ("/ws/gamma", "third doc"),
            ("/ws/delta", "fourth doc"),
        ];
        let first = publish_generation(root, &docs[..1])?;
        let first_dir =
            std::fs::read_dir(source_backed_index_root(root).join("index-generations"))?
                .next()
                .expect("first generation")?
                .path();
        let reader = cache
            .index_for_generation(root, first.generation_id())?
            .unwrap();
        drop(first);
        cache.evict_stale(root);
        assert_eq!(
            cache.cached_generation_id().as_deref(),
            Some(reader.generation_id())
        );

        drop(publish_generation(root, &docs[..2])?);
        cache.evict_stale(root);
        assert_eq!(cache.cached_generation_id(), None);
        drop(publish_generation(root, &docs[..3])?);
        // The first generation is now outside both recovery slots.
        assert!(first_dir.is_dir());
        assert_eq!(reader.event_type_count("message")?, 1);
        drop(reader);

        // An ordinary writer should reclaim it without another query.
        drop(publish_generation(root, &docs)?);
        assert!(!first_dir.try_exists()?);
        Ok(())
    }

    #[test]
    fn daemon_scan_cache_clears_stale_index_when_generation_mismatches() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let index_v1 = publish_generation(temp.path(), &[("/ws/alpha", "first doc")])?;
        let cache = DaemonSemanticScanCache::default();

        let opened = cache.index_for_generation(temp.path(), index_v1.generation_id())?;
        assert!(opened.is_some());
        assert_eq!(
            cache.cached_generation_id().as_deref(),
            Some(index_v1.generation_id())
        );

        // Publish generation v2; requesting a mismatched generation must clear the stale v1 pin.
        let index_v2 = publish_generation(
            temp.path(),
            &[("/ws/alpha", "first doc"), ("/ws/beta", "second doc")],
        )?;
        assert_ne!(index_v1.generation_id(), index_v2.generation_id());
        let mismatched = cache.index_for_generation(temp.path(), &"0".repeat(64))?;
        assert!(mismatched.is_none());
        assert_eq!(cache.cached_generation_id(), None);
        Ok(())
    }
}

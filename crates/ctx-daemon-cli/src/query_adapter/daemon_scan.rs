use std::{path::Path, time::Duration as StdDuration};

use anyhow::{anyhow, Result};
use ctx_history_index::{CompiledSearchFilter, EventSearchCandidate, VerifiedIndex};
use ctx_semantic_index::{
    SemanticModelContract, SemanticNotReady, SemanticQueryPin, SemanticScanHit,
};
use serde_json::{json, Value};

use crate::{
    compact_json,
    query_service::{daemon_query_request, DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION},
};

const DAEMON_SCAN_REQUEST_MAX_BYTES: usize = 240 * 1024;
const DAEMON_SCAN_RESPONSE_MAX_BYTES: u64 = 4 * 1024 * 1024;

pub(super) fn try_daemon_scan_generation(
    data_root: &Path,
    index: &VerifiedIndex,
    contract: &SemanticModelContract,
    pin: &SemanticQueryPin,
    filter: &CompiledSearchFilter,
    embeddings: &[Vec<f32>],
    candidate_limit: usize,
) -> Result<Option<(Vec<EventSearchCandidate>, Value)>> {
    try_daemon_scan_generation_with(
        index,
        contract,
        pin,
        filter,
        embeddings,
        candidate_limit,
        |request| {
            daemon_query_request(
                data_root,
                request,
                StdDuration::from_secs(30),
                DAEMON_SCAN_RESPONSE_MAX_BYTES,
            )
        },
    )
}

pub(super) fn try_daemon_scan_generation_with<SendRequest>(
    index: &VerifiedIndex,
    contract: &SemanticModelContract,
    pin: &SemanticQueryPin,
    filter: &CompiledSearchFilter,
    embeddings: &[Vec<f32>],
    candidate_limit: usize,
    mut send_request: SendRequest,
) -> Result<Option<(Vec<EventSearchCandidate>, Value)>>
where
    SendRequest: FnMut(Value) -> Result<Option<Value>>,
{
    if embeddings.is_empty() {
        return Ok(None);
    }
    let request = daemon_scan_request(index, contract, filter, embeddings, candidate_limit)?;
    let encoded_len = serde_json::to_vec(&request)?.len();
    if encoded_len > DAEMON_SCAN_REQUEST_MAX_BYTES {
        return Ok(None);
    }
    let response = match send_request(request) {
        Ok(Some(response)) => response,
        Ok(None) | Err(_) => return Ok(None),
    };
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        if let Some(not_ready) = response.get("not_ready").and_then(Value::as_object) {
            if let Some(code) = not_ready
                .get("code")
                .and_then(Value::as_str)
                .and_then(known_not_ready_code)
            {
                let detail = response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("daemon semantic scan failed");
                let nr_detail = not_ready
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or(detail);
                let retryable = not_ready
                    .get("retryable")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                return Err(anyhow::Error::new(SemanticNotReady::new_with_retryable(
                    code, nr_detail, retryable,
                )));
            }
        }
        return Ok(None);
    }
    if validate_daemon_response_contract(&response, contract).is_err() {
        return Ok(None);
    }
    let hits_value = response
        .get("hits")
        .ok_or_else(|| anyhow!("daemon scan_generation response missing hits"))?;
    let hits: Vec<SemanticScanHit> = serde_json::from_value(hits_value.clone())
        .map_err(|error| anyhow!("invalid daemon scan_generation hits: {error}"))?;
    let diagnostics = response
        .get("diagnostics")
        .cloned()
        .ok_or_else(|| anyhow!("daemon scan_generation response missing diagnostics"))?;
    let candidates = pin.hydrate_scan_hits(index, hits, embeddings.len(), candidate_limit)?;
    Ok(Some((candidates, diagnostics)))
}

fn daemon_scan_request(
    index: &VerifiedIndex,
    contract: &SemanticModelContract,
    filter: &CompiledSearchFilter,
    embeddings: &[Vec<f32>],
    candidate_limit: usize,
) -> Result<Value> {
    let embeddings_hex = embeddings
        .iter()
        .map(|embedding| encode_f32_le_hex(embedding))
        .collect::<Vec<_>>();
    Ok(compact_json(json!({
        "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
        "op": "scan_generation",
        "model_key": contract.model_key(),
        "model_contract_fingerprint": contract.fingerprint(),
        "executor_route_identity": contract.executor_route_identity(),
        "core_generation_id": index.generation_id(),
        "candidate_limit": candidate_limit,
        "filter": serde_json::to_value(filter.filters())?,
        "embeddings_hex": embeddings_hex,
    })))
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

pub(super) fn daemon_query_embedding(
    data_root: &Path,
    contract: &SemanticModelContract,
    semantic_text: &str,
) -> Result<Option<(Vec<f32>, u64)>> {
    let Some(response) = daemon_query_request(
        data_root,
        daemon_query_embedding_request(contract, semantic_text),
        StdDuration::from_secs(30),
        1024 * 1024,
    )?
    else {
        return Ok(None);
    };
    parse_daemon_query_embedding_response(&response, contract).map(Some)
}

pub(super) fn daemon_query_embedding_request(
    contract: &SemanticModelContract,
    semantic_text: &str,
) -> Value {
    compact_json(json!({
        "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
        "op": "embed_query",
        "model_key": contract.model_key(),
        "model_contract_fingerprint": contract.fingerprint(),
        "executor_route_identity": contract.executor_route_identity(),
        "text": semantic_text,
    }))
}

fn validate_daemon_response_contract(
    response: &Value,
    contract: &SemanticModelContract,
) -> Result<()> {
    if response.get("schema_version").and_then(Value::as_u64)
        != Some(DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION)
    {
        return Err(anyhow!("daemon query response schema_version mismatch"));
    }
    let model_key = response
        .get("model_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    if model_key != contract.model_key() {
        return Err(anyhow!("daemon query response model key mismatch"));
    }
    let model_contract_fingerprint = response
        .get("model_contract_fingerprint")
        .and_then(Value::as_str)
        .unwrap_or("");
    if model_contract_fingerprint != contract.fingerprint() {
        return Err(anyhow!(
            "daemon query response model contract fingerprint mismatch"
        ));
    }
    let executor_route_identity = response
        .get("executor_route_identity")
        .and_then(Value::as_str)
        .unwrap_or("");
    if executor_route_identity != contract.executor_route_identity() {
        return Err(anyhow!(
            "daemon query response executor route identity mismatch"
        ));
    }
    Ok(())
}

pub(super) fn parse_daemon_query_embedding_response(
    response: &Value,
    contract: &SemanticModelContract,
) -> Result<(Vec<f32>, u64)> {
    let ok = response.get("ok").and_then(Value::as_bool);
    validate_daemon_response_contract(response, contract)?;
    if ok != Some(true) {
        let message = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("daemon query failed");
        return Err(anyhow!("{message}"));
    }
    let query_embed_ms = response
        .get("query_embed_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let embedding = response
        .get("embedding")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("daemon query response missing embedding"))?
        .iter()
        .map(|value| {
            value
                .as_f64()
                .map(|value| value as f32)
                .ok_or_else(|| anyhow!("daemon query embedding contains a non-number"))
        })
        .collect::<Result<Vec<_>>>()?;
    if embedding.len() != contract.dimensions() {
        return Err(anyhow!(
            "daemon query embedding returned {} dimensions, expected {}",
            embedding.len(),
            contract.dimensions()
        ));
    }
    if embedding.iter().any(|value| !value.is_finite()) {
        return Err(anyhow!(
            "daemon query embedding contains a non-finite value"
        ));
    }
    let norm_squared = embedding.iter().fold(0.0_f64, |norm_squared, value| {
        f64::from(*value).mul_add(f64::from(*value), norm_squared)
    });
    const NORMALIZED_NORM_SQUARED_TOLERANCE: f64 = 1.0e-3;
    if !norm_squared.is_finite() || (norm_squared - 1.0).abs() > NORMALIZED_NORM_SQUARED_TOLERANCE {
        return Err(anyhow!(
            "daemon query embedding is not L2-normalized (norm squared {norm_squared})"
        ));
    }
    Ok((embedding, query_embed_ms))
}

fn known_not_ready_code(code: &str) -> Option<&'static str> {
    match code {
        "semantic_store_unavailable" => Some("semantic_store_unavailable"),
        "semantic_store_missing" => Some("semantic_store_missing"),
        "semantic_generation_unreadable" => Some("semantic_generation_unreadable"),
        "semantic_generation_not_acknowledged" => Some("semantic_generation_not_acknowledged"),
        "semantic_query_service_unavailable" => Some("semantic_query_service_unavailable"),
        "semantic_projection_event_mismatch" => Some("semantic_projection_event_mismatch"),
        "semantic_generation_receipt_mismatch" => Some("semantic_generation_receipt_mismatch"),
        "semantic_executor_unavailable" => Some("semantic_executor_unavailable"),
        "semantic_executor_configuration_invalid" => {
            Some("semantic_executor_configuration_invalid")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_adapter::{SemanticQueryError, SemanticQuerySession};
    use ctx_history_core::{
        derive_event_id, derive_session_id, CertifiedSource, CoreRecord, EventIdentityInput,
        NativeItemKey, NativeSessionKey, ScannedSourceCounts, SessionIdentityInput, SourceAnchor,
        SourceKey, SourceObservation, TypedKey,
    };
    use ctx_history_index::{EventSearchFilters, GenerationWriter, WriterOptions};
    use ctx_semantic_index::{
        semantic_model_contract, source_backed_semantic_vector_path, SemanticBatchEmbedder,
        SemanticChunkDocument, SemanticVectorStore, SourceBackedSemanticDocumentBuilder,
    };

    struct UnitTestEmbedder(usize);

    impl SemanticBatchEmbedder for UnitTestEmbedder {
        fn document_fits(&mut self, _text: &str) -> Result<bool> {
            Ok(true)
        }

        fn embed_chunks(&mut self, chunks: &[SemanticChunkDocument]) -> Result<Vec<Vec<f32>>> {
            Ok(chunks
                .iter()
                .map(|_| {
                    let mut v = vec![0.0_f32; self.0];
                    v[0] = 1.0;
                    v
                })
                .collect())
        }
    }

    fn ready_fixture(data_root: &Path) -> Result<(VerifiedIndex, uuid::Uuid, [u8; 32])> {
        let source = SourceKey::derive(
            "codex",
            "codex_session_jsonl",
            "session",
            1,
            SourceAnchor::provider_native(
                "session-file",
                TypedKey::utf8("daemon-scan-cli.jsonl")?,
            )?,
        )?;
        let session_id = derive_session_id(SessionIdentityInput {
            source: &source,
            logical_session_kind: "thread",
            native_session_key: &NativeSessionKey::native_id(
                "session",
                TypedKey::utf8("daemon-scan-cli-session")?,
            )?,
        })?;
        let event_id = derive_event_id(EventIdentityInput {
            source: &source,
            session_id,
            logical_item_kind: "message",
            native_item_key: &NativeItemKey::native_id("message", TypedKey::U64(1))?,
            subrecord_selector: None,
        })?;
        let index_root = data_root.join("index");
        let mut writer = GenerationWriter::open(&index_root, WriterOptions::default())?
            .into_writer()
            .map_err(crate::committed_generation_recovery_error)?;
        writer.begin_source(source.clone())?;
        let mut record = CoreRecord::new_selected(
            event_id,
            session_id,
            source.clone(),
            1,
            "message",
            "test-v1",
            "daemon fallback test body",
        )?;
        record.role = Some("user".to_owned());
        writer.add_core_record(record)?;
        let obs = SourceObservation::new(source, "daemon-scan-cli".to_owned(), vec![1])?;
        writer.certify_source(CertifiedSource::certify(
            obs.clone(),
            obs,
            "test-parser-v1",
            [7; 32],
            ScannedSourceCounts {
                complete_records: 1,
                retained_records: 1,
                indexed_documents: 1,
                certified_bytes: 25,
                ..ScannedSourceCounts::default()
            },
        )?)?;
        writer.commit(|_| true)?;
        let index = VerifiedIndex::open_pinned(&index_root)?;
        let contract = semantic_model_contract();
        let mut store =
            SemanticVectorStore::open(&source_backed_semantic_vector_path(data_root), contract)?;
        let mut builder = SourceBackedSemanticDocumentBuilder::new(&index);
        let mut embedder = UnitTestEmbedder(contract.dimensions());
        let outcome = store.reconcile_source_backed_index_with_checkpoint(
            &index,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
        )?;
        assert!(outcome.ready());
        let filter = CompiledSearchFilter::compile(EventSearchFilters::default())?;
        let projection = index.semantic_filter_projection(&filter)?;
        let digest = projection
            .event_identity_digest(event_id.as_uuid())
            .expect("event identity digest");
        Ok((index, event_id.as_uuid(), digest))
    }

    fn unit_query() -> Vec<f32> {
        let mut q = vec![0.0_f32; semantic_model_contract().dimensions()];
        q[0] = 1.0;
        q
    }

    #[test]
    fn daemon_scan_falls_back_to_local_on_disconnect_semantic_disabled_and_contract_mismatch(
    ) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (index, event_id, _) = ready_fixture(temp.path())?;
        let contract = semantic_model_contract();
        let filter = CompiledSearchFilter::compile(EventSearchFilters::default())?;

        type MockDaemonSend = Box<dyn FnMut(Value) -> Result<Option<Value>>>;
        let fallback_cases: Vec<(&str, MockDaemonSend)> = vec![
            (
                "mid-IPC disconnect",
                Box::new(|_| Err(anyhow!("unexpected EOF while reading daemon response"))),
            ),
            (
                "semantic disabled on daemon",
                Box::new(|_| {
                    Ok(Some(json!({
                        "ok": false,
                        "error": "semantic embedding executor is not active",
                    })))
                }),
            ),
            (
                "daemon rotated model contract (error response)",
                Box::new(|_| {
                    Ok(Some(json!({
                        "ok": false,
                        "error": "daemon query model contract fingerprint mismatch",
                    })))
                }),
            ),
            (
                "daemon rejected unknown filter field",
                Box::new(|_| {
                    Ok(Some(json!({
                        "ok": false,
                        "error": "invalid daemon scan_generation filter: unknown field `future_flag`",
                    })))
                }),
            ),
            (
                "ok response with mismatched schema_version",
                Box::new(|_| {
                    Ok(Some(json!({
                        "ok": true,
                        "schema_version": 1,
                        "model_key": contract.model_key(),
                        "model_contract_fingerprint": contract.fingerprint(),
                        "executor_route_identity": contract.executor_route_identity(),
                        "hits": [],
                        "diagnostics": {},
                    })))
                }),
            ),
            (
                "ok response with mismatched model_key",
                Box::new(|_| {
                    Ok(Some(json!({
                        "ok": true,
                        "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                        "model_key": "other-model",
                        "model_contract_fingerprint": contract.fingerprint(),
                        "executor_route_identity": contract.executor_route_identity(),
                        "hits": [],
                        "diagnostics": {},
                    })))
                }),
            ),
            (
                "ok response with mismatched model_contract_fingerprint",
                Box::new(|_| {
                    Ok(Some(json!({
                        "ok": true,
                        "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                        "model_key": contract.model_key(),
                        "model_contract_fingerprint": "sha256:other",
                        "executor_route_identity": contract.executor_route_identity(),
                        "hits": [],
                        "diagnostics": {},
                    })))
                }),
            ),
            (
                "ok response with mismatched executor_route_identity",
                Box::new(|_| {
                    Ok(Some(json!({
                        "ok": true,
                        "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                        "model_key": contract.model_key(),
                        "model_contract_fingerprint": contract.fingerprint(),
                        "executor_route_identity": "sha256:other-route",
                        "hits": [],
                        "diagnostics": {},
                    })))
                }),
            ),
        ];

        for (case, send_request) in fallback_cases {
            let pin = SemanticQueryPin::preflight_lazy(&index, temp.path(), contract)?;
            let mut session = SemanticQuerySession::from_pin(&index, temp.path(), pin);
            session
                .prepare_alternative_with("query", |_, _, _| Ok(Some((unit_query(), 1))))
                .map_err(|err| anyhow!("prepare failed for {case}: {err:?}"))?;
            let (candidates, _) = session
                .search_with_daemon_request(&filter, 10, send_request)
                .map_err(|err| anyhow!("expected local fallback for {case}, got: {err:?}"))?;
            assert_eq!(candidates.len(), 1, "case {case}");
            assert_eq!(candidates[0].event.event_id, event_id, "case {case}");
        }

        // Known not_ready response still propagates SemanticNotReady instead of silently masking it.
        let pin = SemanticQueryPin::preflight_lazy(&index, temp.path(), contract)?;
        let mut session = SemanticQuerySession::from_pin(&index, temp.path(), pin);
        session
            .prepare_alternative_with("query", |_, _, _| Ok(Some((unit_query(), 1))))
            .map_err(|err| anyhow!("prepare failed: {err:?}"))?;
        let not_ready_err = session
            .search_with_daemon_request(&filter, 10, |_| {
                Ok(Some(json!({
                    "ok": false,
                    "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                    "not_ready": {
                        "code": "semantic_generation_not_acknowledged",
                        "detail": "generation not ready",
                        "retryable": true,
                    },
                    "error": "generation not ready",
                })))
            })
            .expect_err("known not_ready must propagate");
        assert!(matches!(
            not_ready_err,
            SemanticQueryError::NotReady {
                code: "semantic_generation_not_acknowledged",
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn daemon_scan_rejects_malformed_nan_or_duplicate_hits_in_ok_response() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (index, event_id, digest) = ready_fixture(temp.path())?;
        let contract = semantic_model_contract();
        let filter = CompiledSearchFilter::compile(EventSearchFilters::default())?;
        let pin = SemanticQueryPin::preflight_lazy(&index, temp.path(), contract)?;

        let nan_hit = SemanticScanHit {
            event_id,
            event_identity_digest: digest,
            similarity_bits: f32::NAN.to_bits(),
            query_ordinal: 0,
            source_text_hash: "a".repeat(64),
            start_char: 0,
            end_char: 5,
        };
        let valid_hit = SemanticScanHit {
            similarity_bits: 0.9_f32.to_bits(),
            ..nan_hit.clone()
        };

        for bad_hits in [vec![nan_hit], vec![valid_hit.clone(), valid_hit]] {
            let err = try_daemon_scan_generation_with(
                &index,
                contract,
                &pin,
                &filter,
                &[unit_query()],
                10,
                |_| {
                    Ok(Some(json!({
                        "ok": true,
                        "schema_version": DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                        "model_key": contract.model_key(),
                        "model_contract_fingerprint": contract.fingerprint(),
                        "executor_route_identity": contract.executor_route_identity(),
                        "hits": bad_hits,
                        "diagnostics": {},
                    })))
                },
            )
            .expect_err("malformed daemon scan hits must be rejected");
            assert!(
                err.to_string().contains("invalid score")
                    || err.to_string().contains("duplicate event"),
                "unexpected error: {err}"
            );
        }
        Ok(())
    }
}

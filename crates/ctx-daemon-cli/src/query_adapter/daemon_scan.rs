use std::{path::Path, time::Duration as StdDuration};

use anyhow::{anyhow, Result};
use ctx_daemon_service::DaemonQueryServiceUnavailable;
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
    if embeddings.is_empty() {
        return Ok(None);
    }
    let request = daemon_scan_request(index, contract, filter, embeddings, candidate_limit)?;
    let encoded_len = serde_json::to_vec(&request)?.len();
    if encoded_len > DAEMON_SCAN_REQUEST_MAX_BYTES {
        return Ok(None);
    }
    let response = match daemon_query_request(
        data_root,
        request,
        StdDuration::from_secs(30),
        DAEMON_SCAN_RESPONSE_MAX_BYTES,
    ) {
        Ok(Some(response)) => response,
        Ok(None) => return Ok(None),
        Err(error)
            if error
                .downcast_ref::<DaemonQueryServiceUnavailable>()
                .is_some() =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        if response
            .get("fallback_local")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let detail = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("daemon semantic scan failed");
        if detail.contains("unknown daemon query operation") {
            return Ok(None);
        }
        if let Some(not_ready) = response.get("not_ready").and_then(Value::as_object) {
            if let Some(code) = not_ready
                .get("code")
                .and_then(Value::as_str)
                .and_then(known_not_ready_code)
            {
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
        return Err(anyhow!("{detail}"));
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
    let candidates = pin.hydrate_scan_hits(index, hits, candidate_limit)?;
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

pub(super) fn parse_daemon_query_embedding_response(
    response: &Value,
    contract: &SemanticModelContract,
) -> Result<(Vec<f32>, u64)> {
    let ok = response.get("ok").and_then(Value::as_bool);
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

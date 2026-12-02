use std::{
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
    time::SystemTime,
};

use ctx_history_core::{AgentScope, CaptureProvider, ProviderNativeSessionRelationship};
use serde_json::{json, Value};

use crate::common::io::{
    read_provider_jsonl_line_or_skip_oversized, OpenedProviderSourceFile, ProviderJsonlLineRead,
};
use crate::{CaptureError, Result, CODEX_SESSION_SOURCE_FORMAT};
use ctx_history_capture_model::time::{parse_rfc3339_utc, system_time_ms};

use crate::provider::codex::nativepath::{
    opened_codex_file_observation_allow_append, CodexFileObservation,
};
use crate::provider::codex::session_meta::{
    select_codex_session_meta_owner, CodexSessionMetaIdentity,
    MAX_CODEX_SESSION_META_PREFIX_RECORDS,
};
use crate::provider::codex::{CODEX_CAPTURE_REVISION, CODEX_POLICY_REVISION};

pub(crate) const CODEX_CATALOG_MAX_SOURCES: usize = 131_072;
const CODEX_COMPRESSED_CATALOG_MAX_DECODED_PREFIX_BYTES: u64 = 32 * 1024 * 1024;
const CODEX_COMPRESSED_CATALOG_MAX_WINDOW_LOG: u32 = 27;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CatalogSession {
    pub(crate) provider: CaptureProvider,
    pub(crate) source_format: String,
    pub(crate) source_root: String,
    pub(crate) source_path: String,
    pub(crate) external_session_id: Option<String>,
    pub(crate) agent_type: AgentScope,
    pub(crate) role_hint: Option<String>,
    pub(crate) external_agent_id: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) session_started_at_ms: Option<i64>,
    pub(crate) file_size_bytes: u64,
    pub(crate) file_modified_at_ms: i64,
    pub(crate) cataloged_at_ms: i64,
    pub(crate) metadata: Value,
}

fn hex_digest(value: &[u8; 32]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

pub(crate) fn ensure_catalog_source_bound(source_count: usize) -> Result<()> {
    if source_count > CODEX_CATALOG_MAX_SOURCES {
        return Err(CaptureError::InvalidPayload(format!(
            "Codex catalog contains {source_count} sources; maximum is {CODEX_CATALOG_MAX_SOURCES}"
        )));
    }
    Ok(())
}

pub(crate) fn catalog_codex_explicit_session_opened(
    path: &Path,
    opened: &OpenedProviderSourceFile,
) -> Result<CatalogSession> {
    let observation = opened_codex_file_observation_allow_append(path, opened.file())?;
    opened.revalidate_same_object()?;
    catalog_codex_session_opened(
        path,
        opened,
        &path.display().to_string(),
        &observation,
        system_time_ms(SystemTime::now()),
    )
}

fn catalog_codex_session_opened(
    path: &Path,
    opened: &OpenedProviderSourceFile,
    source_root: &str,
    observation: &CodexFileObservation,
    cataloged_at_ms: i64,
) -> Result<CatalogSession> {
    let session_meta = read_codex_session_meta_from_opened(path, opened, observation.len)?;
    let payload = session_meta.as_ref().and_then(|value| value.get("payload"));
    let source = payload
        .and_then(|payload| payload.get("source"))
        .cloned()
        .unwrap_or(Value::Null);
    let parent_thread_id = payload
        .and_then(|payload| payload.get("parent_thread_id"))
        .and_then(Value::as_str);
    let forked_from_id = payload
        .and_then(|payload| payload.get("forked_from_id"))
        .and_then(Value::as_str);
    let history_base_thread_id = payload
        .and_then(|payload| payload.pointer("/history_base/thread_id"))
        .and_then(Value::as_str)
        .filter(|id| payload.and_then(|p| p.get("id")).and_then(Value::as_str) != Some(*id));
    let external_session_id = payload
        .and_then(|payload| payload.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            (!is_codex_compressed_session_rollout_path(path))
                .then(|| codex_session_id_from_path(path))
                .flatten()
        });
    let session_started_at_ms = payload
        .and_then(|payload| payload.get("timestamp"))
        .and_then(Value::as_str)
        .or_else(|| {
            session_meta
                .as_ref()
                .and_then(|value| value.get("timestamp"))
                .and_then(Value::as_str)
        })
        .and_then(parse_rfc3339_utc)
        .map(|timestamp| timestamp.timestamp_millis());
    let agent_type = if parent_thread_id.is_none()
        && forked_from_id.is_none()
        && history_base_thread_id.is_none()
    {
        AgentScope::Primary
    } else {
        AgentScope::Subagent
    };
    let role_hint = payload
        .and_then(|payload| payload.get("agent_role"))
        .and_then(Value::as_str)
        .filter(|role| !role.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| Some(agent_type.as_str().to_owned()));

    Ok(CatalogSession {
        provider: CaptureProvider::Codex,
        source_format: CODEX_SESSION_SOURCE_FORMAT.to_owned(),
        source_root: source_root.to_owned(),
        source_path: path.display().to_string(),
        external_session_id,
        agent_type,
        role_hint,
        external_agent_id: payload
            .and_then(|payload| payload.get("agent_nickname"))
            .and_then(Value::as_str)
            .filter(|agent| !agent.trim().is_empty())
            .map(str::to_owned),
        cwd: payload
            .and_then(|payload| payload.get("cwd"))
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.trim().is_empty())
            .map(str::to_owned),
        session_started_at_ms,
        file_size_bytes: observation.len,
        file_modified_at_ms: observation.modified_at_ms,
        cataloged_at_ms,
        metadata: json!({
            "inventory_file_change_token_v1": hex_digest(&observation.change_token),
            "inventory_file_stable_token_v1": observation.stable_token.as_ref().map(hex_digest),
            "normalization_capture_revision": CODEX_CAPTURE_REVISION,
            "normalization_policy_revision": CODEX_POLICY_REVISION,
            "originator": payload.and_then(|payload| payload.get("originator")).and_then(Value::as_str),
            "cli_version": payload.and_then(|payload| payload.get("cli_version")).and_then(Value::as_str),
            "model_provider": payload.and_then(|payload| payload.get("model_provider")).and_then(Value::as_str),
            "source_kind": codex_source_kind(&source),
            "source": source,
            "catalog_scope": "session_meta",
        }),
    })
}
fn read_codex_session_meta_from_opened(
    path: &Path,
    opened: &OpenedProviderSourceFile,
    observation_length: u64,
) -> Result<Option<Value>> {
    let first = read_codex_session_meta(path, opened, observation_length)?;
    opened.revalidate_same_object()?;
    let second = read_codex_session_meta(path, opened, observation_length)?;
    opened.revalidate_same_object()?;
    if first != second {
        return Err(CaptureError::SourceChangedDuringCapture);
    }
    Ok(first)
}

fn read_codex_session_meta(
    path: &Path,
    opened: &OpenedProviderSourceFile,
    observation_length: u64,
) -> Result<Option<Value>> {
    let mut file = opened.file().try_clone()?;
    file.seek(SeekFrom::Start(0))?;
    #[cfg(all(unix, any(test, feature = "test-support")))]
    let file = ctx_history_source_io::read_metrics::CountedFile::new(file);
    let expected_owner = codex_canonical_session_id_from_path(path);
    if !is_codex_compressed_session_rollout_path(path) {
        return read_codex_session_meta_from_reader(
            BufReader::new(file.take(observation_length)),
            expected_owner.as_deref(),
        );
    }
    let compressed_length = observation_length;
    if compressed_length == 0
        || compressed_length > ctx_history_jsonl::MAX_STANDARD_ZSTD_COMPRESSED_BYTES
    {
        return Err(CaptureError::InvalidPayload(format!(
            "Codex compressed catalog source is empty or exceeds the bounded physical limit (compressed_bytes={compressed_length}, limit_bytes={})",
            ctx_history_jsonl::MAX_STANDARD_ZSTD_COMPRESSED_BYTES,
        )));
    }
    if opened.file().metadata()?.len() < compressed_length {
        return Err(CaptureError::SourceChangedDuringCapture);
    }
    let mut decoder =
        zstd::stream::read::Decoder::new(file.take(compressed_length)).map_err(|error| {
            if opened
                .file()
                .metadata()
                .is_ok_and(|metadata| metadata.len() < compressed_length)
            {
                return CaptureError::SourceChangedDuringCapture;
            }
            CaptureError::InvalidPayload(format!(
                "invalid Codex compressed catalog source header: {error}"
            ))
        })?;
    decoder.window_log_max(CODEX_COMPRESSED_CATALOG_MAX_WINDOW_LOG)?;
    let mut reader = BufReader::new(
        decoder.take(CODEX_COMPRESSED_CATALOG_MAX_DECODED_PREFIX_BYTES.saturating_add(1)),
    );
    let session_meta = read_codex_session_meta_from_reader(&mut reader, expected_owner.as_deref())
        .map_err(|error| match error {
            // Zstandard reports malformed/truncated frames through io::Error.
            // Preserve real filesystem errors instead of quarantining a
            // resource failure as corrupt input, and treat mid-probe
            // truncation below `compressed_length` as retryable churn.
            CaptureError::Io(error)
                if error.raw_os_error().is_none()
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::Other
                            | std::io::ErrorKind::InvalidData
                            | std::io::ErrorKind::UnexpectedEof
                    ) =>
            {
                if opened
                    .file()
                    .metadata()
                    .is_ok_and(|metadata| metadata.len() < compressed_length)
                {
                    return CaptureError::SourceChangedDuringCapture;
                }
                CaptureError::InvalidPayload(format!(
                    "corrupt or truncated Codex compressed catalog source: {error}"
                ))
            }
            error => error,
        })?;
    if session_meta.is_none() && reader.get_ref().limit() == 0 {
        return Err(CaptureError::InvalidPayload(format!(
            "Codex compressed catalog prefix exceeds the bounded decompression limit (compressed_bytes={compressed_length}, decoded_bytes_at_least={}, limit_bytes={CODEX_COMPRESSED_CATALOG_MAX_DECODED_PREFIX_BYTES})",
            CODEX_COMPRESSED_CATALOG_MAX_DECODED_PREFIX_BYTES.saturating_add(1),
        )));
    }
    Ok(session_meta)
}

fn read_codex_session_meta_from_reader(
    mut reader: impl std::io::BufRead,
    expected_owner: Option<&str>,
) -> Result<Option<Value>> {
    let mut line = Vec::new();
    let mut first_session_meta = None;
    let mut metadata = Vec::new();
    let mut identities = Vec::new();
    for _ in 0..MAX_CODEX_SESSION_META_PREFIX_RECORDS {
        match read_provider_jsonl_line_or_skip_oversized(&mut reader, &mut line)? {
            ProviderJsonlLineRead::Eof => break,
            ProviderJsonlLineRead::Line { .. } => {}
            ProviderJsonlLineRead::Oversized { .. } => continue,
        }
        if !line.contains(&b'{') || !contains_bytes(&line, br#""session_meta""#) {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        if first_session_meta.is_none() {
            first_session_meta = Some(value.clone());
        }
        if let Some(identity) = codex_session_meta_identity(&value) {
            metadata.push(value);
            identities.push(identity);
        }
    }
    if identities.is_empty() {
        return Ok(first_session_meta);
    }
    let owner = select_codex_session_meta_owner(&identities, expected_owner).ok_or_else(|| {
        CaptureError::InvalidPayload(
            "Codex catalog prefix contains conflicting session_meta owners".to_owned(),
        )
    })?;
    Ok(metadata.get(owner).cloned())
}

fn codex_session_meta_identity(value: &Value) -> Option<CodexSessionMetaIdentity> {
    let payload = value.get("payload")?;
    let native_session_id = codex_native_session_id_from_meta(value)?;
    let provider_root_native_session_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned);
    let parent_thread_id = payload.get("parent_thread_id").and_then(Value::as_str);
    let forked_from_id = payload.get("forked_from_id").and_then(Value::as_str);
    let history_base_thread_id = payload
        .pointer("/history_base/thread_id")
        .and_then(Value::as_str);
    let source = payload.get("source").cloned().unwrap_or(Value::Null);
    let (parent_native_session_id, session_relationship) = codex_session_relationship(
        &native_session_id,
        &source,
        parent_thread_id,
        forked_from_id,
        history_base_thread_id,
        provider_root_native_session_id.as_deref(),
    );
    let root_native_session_id = match session_relationship {
        Some(ProviderNativeSessionRelationship::Root) | None => None,
        Some(_) => provider_root_native_session_id
            .filter(|root_native_session_id| root_native_session_id != &native_session_id),
    };
    Some(CodexSessionMetaIdentity {
        native_session_id,
        parent_native_session_id,
        root_native_session_id,
        session_relationship,
    })
}

/// Returns whether a raw `.jsonl` rollout contains at least one newline-
/// terminated line within `observation_length` bytes. Used by terminal
/// membership probes so an in-progress header write does not fall back to a
/// filename stem while deletions are staged.
pub(crate) fn codex_raw_jsonl_has_complete_first_record(
    opened: &OpenedProviderSourceFile,
    observation_length: u64,
) -> Result<bool> {
    if observation_length == 0 {
        return Ok(false);
    }
    let mut file = opened.file().try_clone()?;
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::new(file.take(observation_length));
    let mut line = Vec::new();
    match read_provider_jsonl_line_or_skip_oversized(&mut reader, &mut line)? {
        ProviderJsonlLineRead::Eof => Ok(false),
        ProviderJsonlLineRead::Oversized { .. } => Ok(true),
        ProviderJsonlLineRead::Line { .. } => Ok(line.ends_with(b"\n")),
    }
}

/// Reads only the bounded session-meta prefix needed to identify a newly
/// appearing Codex membership candidate. This deliberately avoids cataloging
/// or hashing the transcript body.
pub(crate) fn probe_codex_native_session_id(
    path: &Path,
    opened: &OpenedProviderSourceFile,
    compressed_length: u64,
) -> Result<Option<String>> {
    let first = read_codex_session_meta(path, opened, compressed_length)?
        .as_ref()
        .and_then(codex_native_session_id_from_meta);
    opened.revalidate_same_object()?;
    let second = read_codex_session_meta(path, opened, compressed_length)?
        .as_ref()
        .and_then(codex_native_session_id_from_meta);
    opened.revalidate_same_object()?;
    if first != second {
        return Err(CaptureError::SourceChangedDuringCapture);
    }
    Ok(first)
}

fn codex_native_session_id_from_meta(value: &Value) -> Option<String> {
    value
        .get("payload")
        .and_then(|payload| payload.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
}
fn codex_parent_session_id(source: &Value) -> std::result::Result<Option<String>, ()> {
    // A declared spawn with no usable parent is uncertainty, not absence of a
    // child claim. Inspect every accepted carrier so fallback order cannot hide
    // malformed or conflicting native metadata.
    let mut parent = None;
    for spawn in [
        source.pointer("/subagent/thread_spawn"),
        source.get("thread_spawn"),
    ]
    .into_iter()
    .flatten()
    {
        if spawn.get("parent_thread_id").is_none() {
            return Err(());
        }
    }
    for claim in [
        source.pointer("/subagent/thread_spawn/parent_thread_id"),
        source.pointer("/thread_spawn/parent_thread_id"),
        source.get("parent_thread_id"),
    ]
    .into_iter()
    .flatten()
    {
        let value = claim
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or(())?;
        if parent.as_deref().is_some_and(|prior| prior != value) {
            return Err(());
        }
        parent = Some(value.to_owned());
    }
    Ok(parent)
}

pub(crate) fn codex_session_relationship(
    native_session_id: &str,
    source: &Value,
    parent_thread_id: Option<&str>,
    forked_from_id: Option<&str>,
    history_base_thread_id: Option<&str>,
    provider_root_native_session_id: Option<&str>,
) -> (Option<String>, Option<ProviderNativeSessionRelationship>) {
    let Ok(source_parent) = codex_parent_session_id(source) else {
        return (None, None);
    };
    if [parent_thread_id, forked_from_id, history_base_thread_id]
        .into_iter()
        .flatten()
        .any(|id| id.trim().is_empty())
    {
        return (None, None);
    }
    let direct_parent = parent_thread_id
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned);
    let forked_parent = forked_from_id
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned);
    // history_base identifies a physical paginated prefix. Revert can move it
    // to a previous rollout without changing the logical fork/delegation
    // parent. Use it only as a legacy fallback when no explicit parent exists.
    let history_parent = history_base_thread_id
        .filter(|id| !id.trim().is_empty() && *id != native_session_id)
        .map(str::to_owned);
    let delegated_parent = match (source_parent, direct_parent) {
        (Some(source_parent), Some(direct_parent)) if source_parent != direct_parent => {
            return (Some(source_parent), None);
        }
        (Some(source_parent), _) => Some(source_parent),
        (None, direct_parent) => direct_parent,
    };
    if delegated_parent.is_none()
        && (source.get("subagent").is_some() || source.as_str() == Some("subagent"))
    {
        return (None, None);
    }
    if let Some(parent) = delegated_parent {
        if forked_parent
            .iter()
            .any(|metadata_parent| metadata_parent != &parent)
        {
            return (Some(parent), None);
        }
        return (
            Some(parent),
            Some(ProviderNativeSessionRelationship::Delegated),
        );
    }

    if let Some(parent) = forked_parent {
        return (
            Some(parent),
            Some(ProviderNativeSessionRelationship::Forked),
        );
    }
    if let Some(parent) = history_parent {
        return (
            Some(parent),
            Some(ProviderNativeSessionRelationship::ResumedFrom),
        );
    }
    if provider_root_native_session_id.is_some_and(|root| root != native_session_id) {
        return (None, None);
    }
    (None, Some(ProviderNativeSessionRelationship::Root))
}
pub(crate) fn codex_source_kind(source: &Value) -> Option<String> {
    if let Some(value) = source.as_str().filter(|value| !value.trim().is_empty()) {
        return Some(value.to_owned());
    }
    if source.pointer("/subagent/thread_spawn").is_some() {
        return Some("subagent".to_owned());
    }
    if source.pointer("/thread_spawn").is_some() {
        return Some("thread_spawn".to_owned());
    }
    source
        .as_object()
        .and_then(|object| object.keys().next().cloned())
}
pub(crate) fn codex_session_id_from_path(path: &Path) -> Option<String> {
    let stem = codex_session_file_stem(path)?;
    if stem.len() >= 36 {
        let tail = &stem[stem.len() - 36..];
        if tail.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-') {
            return Some(tail.to_owned());
        }
    }
    (!stem.trim().is_empty()).then(|| stem.to_owned())
}

pub(crate) fn codex_canonical_session_id_from_path(path: &Path) -> Option<String> {
    let stem = codex_session_file_stem(path)?;
    let bytes = stem.as_bytes();
    let tail = codex_uuid_suffix(bytes)?;
    let prefix = &bytes[..bytes.len().saturating_sub(36)];
    if prefix.last() == Some(&b'_') && codex_uuid_suffix(&prefix[..prefix.len() - 1]).is_some() {
        // Revert keeps the thread ID stable but appends a distinct rollout ID
        // after an underscore. The embedded session_meta owns that file.
        return None;
    }
    Some(tail.to_owned())
}

/// A revert keeps its thread owner but has a separate provider rollout ID.
/// Raw and compressed representations intentionally produce the same ID.
pub(crate) fn codex_revert_rollout_id<'a>(path: &'a Path, owner: &str) -> Option<&'a str> {
    let (prefix, rollout) = codex_session_file_stem(path)?.rsplit_once('_')?;
    uuid::Uuid::try_parse(owner).ok()?;
    uuid::Uuid::try_parse(rollout).ok()?;
    (rollout.len() == 36
        && codex_uuid_suffix(prefix.as_bytes()) == Some(owner)
        && codex_uuid_suffix(rollout.as_bytes()) == Some(rollout))
    .then_some(rollout)
}

fn codex_uuid_suffix(bytes: &[u8]) -> Option<&str> {
    let tail = bytes.get(bytes.len().checked_sub(36)?..)?;
    tail.iter()
        .all(|byte| byte.is_ascii_hexdigit() || *byte == b'-')
        .then(|| std::str::from_utf8(tail).ok())
        .flatten()
}

/// Whether the filename is eligible for the Codex session rollout inventory.
pub fn is_codex_session_rollout_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
}

pub(crate) fn is_codex_compressed_session_rollout_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"))
}

pub(crate) fn codex_session_file_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    name.strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, path::PathBuf};

    use serde_json::json;

    use super::*;
    use crate::common::io::open_provider_source_file;

    #[test]
    fn declared_unusable_lineage_is_unknown_in_catalog_identity() {
        for source in [
            json!({"subagent":{"thread_spawn":{"parent_thread_id":17}}}),
            json!({"subagent":{"thread_spawn":{"parent_thread_id":null}}}),
            json!({"subagent":{"thread_spawn":{"parent_thread_id":" "}}}),
            json!({"subagent":{"thread_spawn":{}}}),
            json!({"thread_spawn":{}}),
            json!({"parent_thread_id":false}),
            json!({"subagent":"review"}),
            json!("subagent"),
            json!({"subagent":{"thread_spawn":{"parent_thread_id":"a"}},
                "thread_spawn":{"parent_thread_id":"b"}}),
        ] {
            let value = json!({"type":"session_meta","payload":{
                "id":"owner", "session_id":"owner", "source":source
            }});
            let identity = codex_session_meta_identity(&value).unwrap();
            assert_eq!(identity.session_relationship, None, "{value}");
            assert_eq!(identity.parent_native_session_id, None);
            assert_eq!(identity.root_native_session_id, None);
        }
        let value = json!({"type":"session_meta","payload":{
            "id":"owner", "session_id":"different-owner", "source":"cli"
        }});
        let identity = codex_session_meta_identity(&value).unwrap();
        assert_eq!(identity.session_relationship, None);
        assert_eq!(identity.parent_native_session_id, None);
        assert_eq!(identity.root_native_session_id, None);
    }

    fn compressed_session_meta_frame(native_session_id: &str) -> Vec<u8> {
        let mut line = serde_json::to_vec(&json!({
            "timestamp": "2026-08-18T01:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": native_session_id,
                "timestamp": "2026-08-18T01:00:00Z"
            }
        }))
        .unwrap();
        line.push(b'\n');
        zstd::stream::encode_all(Cursor::new(line), 1).unwrap()
    }

    #[test]
    fn compressed_catalog_probe_rejects_conflicting_concatenated_frame_owners() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("renamed-rollout.jsonl.zst");
        let bytes = [
            compressed_session_meta_frame("019fb000-0000-7000-8000-000000000071"),
            compressed_session_meta_frame("019fb000-0000-7000-8000-000000000072"),
        ]
        .concat();
        std::fs::write(&path, &bytes).unwrap();
        let opened = open_provider_source_file(&path).unwrap();

        let error = probe_codex_native_session_id(&path, &opened, bytes.len() as u64).unwrap_err();
        assert!(matches!(
            error,
            CaptureError::InvalidPayload(detail)
                if detail.contains("conflicting session_meta owners")
        ));
    }

    #[test]
    fn compressed_catalog_probe_accepts_consistent_concatenated_frame_owners() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("renamed-rollout.jsonl.zst");
        let native_session_id = "019fb000-0000-7000-8000-000000000073";
        let bytes = [
            compressed_session_meta_frame(native_session_id),
            compressed_session_meta_frame(native_session_id),
        ]
        .concat();
        std::fs::write(&path, &bytes).unwrap();
        let opened = open_provider_source_file(&path).unwrap();

        assert_eq!(
            probe_codex_native_session_id(&path, &opened, bytes.len() as u64).unwrap(),
            Some(native_session_id.to_owned())
        );
    }

    #[test]
    fn revert_rollout_suffix_defers_to_embedded_thread_owner() {
        let thread_id = "019fb000-0000-7000-8000-000000000074";
        let rollout_id = "019fb000-0000-7000-8000-000000000075";
        for suffix in ["jsonl", "jsonl.zst"] {
            let path = PathBuf::from(format!(
                "rollout-2026-08-19T12-00-00-{thread_id}_{rollout_id}.{suffix}"
            ));
            assert!(codex_canonical_session_id_from_path(&path).is_none());
        }
        let canonical = PathBuf::from(format!("rollout-2026-08-19T12-00-00-{thread_id}.jsonl"));
        assert_eq!(
            codex_canonical_session_id_from_path(&canonical).as_deref(),
            Some(thread_id)
        );
    }
    #[test]
    fn revert_rollout_identity_requires_its_exact_uuid_owner_and_rollout() {
        let owner = "019fb000-0000-7000-8000-0000000000b1";
        let rollout = "019fb000-0000-7000-8000-0000000000b2";
        for extension in ["jsonl", "jsonl.zst"] {
            let path = format!("rollout-{owner}_{rollout}.{extension}");
            assert_eq!(
                codex_revert_rollout_id(Path::new(&path), owner),
                Some(rollout)
            );
            assert_eq!(codex_revert_rollout_id(Path::new(&path), rollout), None);
        }
        for path in [
            format!("rollout-{owner}.jsonl"),
            format!("rollout-{owner}_{rollout}.jsonl.backup"),
            format!("rollout-{owner}_------------------------------------.jsonl"),
            format!("rollout-{owner}_{rollout}x.jsonl"),
        ] {
            assert_eq!(codex_revert_rollout_id(Path::new(&path), owner), None);
        }
    }

    #[test]
    fn same_thread_history_base_is_not_a_parent_cycle() {
        let value = json!({"type":"session_meta","payload":{
            "id":"thread-owner", "session_id":"thread-owner",
            "timestamp":"2026-08-19T12:00:00Z", "source":"vscode",
            "history_mode":"paginated", "history_base":{"thread_id":"thread-owner"}
        }});
        let identity = codex_session_meta_identity(&value).unwrap();
        assert_eq!(identity.parent_native_session_id, None);
        assert_eq!(
            identity.session_relationship,
            Some(ProviderNativeSessionRelationship::Root)
        );
        assert_eq!(select_codex_session_meta_owner(&[identity], None), Some(0));
        for field in ["parent_thread_id", "forked_from_id"] {
            let mut explicit_self_parent = value.clone();
            explicit_self_parent["payload"][field] = json!("thread-owner");
            let identity = codex_session_meta_identity(&explicit_self_parent).unwrap();
            assert_eq!(
                identity.parent_native_session_id.as_deref(),
                Some("thread-owner")
            );
            assert_eq!(select_codex_session_meta_owner(&[identity], None), None);
        }
        let mut different = value.clone();
        different["payload"]["history_base"]["thread_id"] = json!("parent");
        assert_eq!(
            codex_session_meta_identity(&different)
                .unwrap()
                .parent_native_session_id
                .as_deref(),
            Some("parent")
        );
    }

    #[test]
    fn reverted_fork_keeps_its_parent_when_history_base_names_a_previous_rollout() {
        let value = json!({"type":"session_meta","payload":{
            "id":"thread-owner", "timestamp":"2026-09-17T12:00:00Z",
            "source":"cli", "forked_from_id":"original-parent",
            "history_base":{"thread_id":"previous-rollout", "end_ordinal_exclusive":32}
        }});
        let identity = codex_session_meta_identity(&value).unwrap();
        assert_eq!(
            identity.parent_native_session_id.as_deref(),
            Some("original-parent")
        );
        assert_eq!(
            identity.session_relationship,
            Some(ProviderNativeSessionRelationship::Forked)
        );
        assert_eq!(
            select_codex_session_meta_owner(&[identity], Some("thread-owner")),
            Some(0)
        );

        let bytes = serde_json::to_vec(&value).unwrap();
        let owner = read_codex_session_meta_from_reader(Cursor::new(bytes), None)
            .unwrap()
            .unwrap();
        assert_eq!(owner["payload"]["id"], "thread-owner");
    }

    #[test]
    fn paginated_history_does_not_override_or_hide_conflicting_explicit_parents() {
        let mut value = json!({"type":"session_meta","payload":{
            "id":"thread-owner", "timestamp":"2026-09-17T12:00:00Z",
            "source":"cli", "parent_thread_id":"delegating-parent",
            "history_base":{"thread_id":"previous-rollout"}
        }});
        let identity = codex_session_meta_identity(&value).unwrap();
        assert_eq!(
            identity.parent_native_session_id.as_deref(),
            Some("delegating-parent")
        );
        assert_eq!(
            identity.session_relationship,
            Some(ProviderNativeSessionRelationship::Delegated)
        );
        assert_eq!(select_codex_session_meta_owner(&[identity], None), Some(0));

        value["payload"]["forked_from_id"] = json!("conflicting-explicit-parent");
        let identity = codex_session_meta_identity(&value).unwrap();
        assert_eq!(select_codex_session_meta_owner(&[identity], None), None);
    }

    #[test]
    fn raw_jsonl_session_meta_probe_is_bounded_by_observation_length() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("growing-rollout.jsonl");
        let full_line = serde_json::to_vec(&json!({
            "timestamp": "2026-08-18T01:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": "019fb000-0000-7000-8000-000000000099",
                "timestamp": "2026-08-18T01:00:00Z"
            }
        }))
        .unwrap();
        let half = full_line.len() / 2;
        std::fs::write(&path, &full_line[..half]).unwrap();
        let opened = open_provider_source_file(&path).unwrap();

        // Append the rest of the header after opening; probing at the opening
        // observation length must stay bounded and never fail `SourceChanged`.
        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writer.write_all(&full_line[half..]).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();

        assert_eq!(
            probe_codex_native_session_id(&path, &opened, half as u64).unwrap(),
            None
        );
        let full_len = (full_line.len() + 1) as u64;
        assert_eq!(
            probe_codex_native_session_id(&path, &opened, full_len)
                .unwrap()
                .as_deref(),
            Some("019fb000-0000-7000-8000-000000000099")
        );
    }

    #[test]
    fn explicit_codex_catalog_tolerates_append_after_open() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("explicit-rollout.jsonl");
        let meta = serde_json::to_string(&json!({
            "timestamp": "2026-08-18T01:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": "019fb000-0000-7000-8000-00000000009a",
                "timestamp": "2026-08-18T01:00:00Z"
            }
        }))
        .unwrap();
        std::fs::write(&path, format!("{meta}\n")).unwrap();
        let opened = open_provider_source_file(&path).unwrap();

        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(
            writer,
            "{}",
            json!({
                "timestamp": "2026-08-18T01:00:01Z",
                "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "live"}]}
            })
        )
        .unwrap();
        writer.flush().unwrap();

        let cataloged = catalog_codex_explicit_session_opened(&path, &opened).unwrap();
        assert_eq!(
            cataloged.external_session_id.as_deref(),
            Some("019fb000-0000-7000-8000-00000000009a")
        );
    }

    #[test]
    fn zstd_session_meta_probe_truncation_reports_source_changed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rollout-truncated.jsonl.zst");
        let payload = format!(
            "{}\n",
            json!({
                "timestamp": "2026-08-18T01:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "019fb000-0000-7000-8000-00000000009b",
                    "timestamp": "2026-08-18T01:00:00Z"
                }
            })
        );
        let compressed = zstd::stream::encode_all(payload.as_bytes(), 1).unwrap();
        let full_len = compressed.len() as u64;
        std::fs::write(&path, &compressed).unwrap();
        let opened = open_provider_source_file(&path).unwrap();

        // Truncate the open `.jsonl.zst` below the previously observed length
        // before probing: must surface as retryable `SourceChangedDuringCapture`,
        // never `InvalidPayload`.
        let truncated_len = (full_len / 2).max(1);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(truncated_len)
            .unwrap();
        let error = probe_codex_native_session_id(&path, &opened, full_len).unwrap_err();
        assert!(
            matches!(error, CaptureError::SourceChangedDuringCapture),
            "expected SourceChangedDuringCapture on mid-probe zstd truncation, got: {error:?}"
        );

        // Truly corrupt bytes at the full observed length still fail InvalidPayload.
        std::fs::write(&path, vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0xff, 0xff, 0xff]).unwrap();
        let corrupt = open_provider_source_file(&path).unwrap();
        let corrupt_len = corrupt.file().metadata().unwrap().len();
        let error = probe_codex_native_session_id(&path, &corrupt, corrupt_len).unwrap_err();
        assert!(
            matches!(error, CaptureError::InvalidPayload(_)),
            "expected InvalidPayload on corrupt zstd bytes, got: {error:?}"
        );
    }
}

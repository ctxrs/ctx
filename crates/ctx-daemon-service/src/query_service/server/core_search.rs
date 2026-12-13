use std::{collections::BTreeSet, path::Path, time::Instant};

use anyhow::{anyhow, Result};
use ctx_history_index::{SearchContentScope, VerifiedIndex};
use ctx_history_read_application::{
    ActiveSessionExclusion, ArchiveProvenanceMap, HistorySemanticBatch, HistorySemanticError,
    HistorySemanticPort, HistorySemanticQuery, SearchBackend, SearchPolicy, SearchRequest,
    SearchResultCommands,
};
use serde_json::{json, Value};

use crate::compact_json;

use super::semantic_scan::DaemonSemanticScanCache;

const CORE_QUERY_SCHEMA_VERSION: u64 = 1;
const MAX_CORE_QUERY_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_USAGE_CONTEXT_EVENTS_PER_SESSION: usize = 256;

/// Executes the common lexical CLI query against the daemon's generation cache.
/// Requests with filters or semantic ranking stay on the existing foreground
/// path. That keeps the wire contract small while making the default search
/// path use the daemon-owned Tantivy searcher.
pub(super) fn handle_core_search(
    data_root: &Path,
    cache: &DaemonSemanticScanCache,
    request: &Value,
) -> Result<Value> {
    if request.get("schema_version").and_then(Value::as_u64) != Some(CORE_QUERY_SCHEMA_VERSION) {
        return Err(anyhow!(
            "daemon core query schema_version must be {CORE_QUERY_SCHEMA_VERSION}"
        ));
    }
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let terms = request
        .get("terms")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("daemon core query terms must be an array"))?
        .iter()
        .map(|term| {
            term.as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("daemon core query terms must contain strings"))
        })
        .collect::<Result<Vec<_>>>()?;
    let limit = request
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|limit| usize::try_from(limit).ok())
        .ok_or_else(|| anyhow!("daemon core query limit is missing or invalid"))?;
    if limit == 0 {
        return Err(anyhow!("daemon core query limit must be positive"));
    }
    if request.get("backend").and_then(Value::as_str) != Some("lexical")
        || request.get("has_filters").and_then(Value::as_bool) != Some(false)
    {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_QUERY_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "request_not_cache_safe",
        })));
    }

    let Some(generation_id) = cache.active_generation_id(data_root)? else {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_QUERY_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "generation_unavailable",
        })));
    };
    let Some(index) = cache.index_for_generation(data_root, &generation_id)? else {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_QUERY_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "generation_changed",
        })));
    };
    let Some(metadata) = cache.metadata_for_generation(&generation_id) else {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_QUERY_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "generation_changed",
        })));
    };
    if metadata.archive_provenance_required {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_QUERY_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "archive_provenance_requires_local_renderer",
        })));
    }
    if request.get("compact").and_then(Value::as_bool) == Some(true)
        && cache.retained_peer_available(data_root)?
    {
        return Ok(compact_json(json!({
            "ok": false,
            "schema_version": CORE_QUERY_SCHEMA_VERSION,
            "fallback_local": true,
            "reason": "retained_peer_required_for_compact_output",
        })));
    }

    let active_session = request
        .get("active_session")
        .and_then(Value::as_object)
        .and_then(|value| {
            Some(ActiveSessionExclusion {
                provider: value.get("provider")?.as_str()?.to_owned(),
                provider_session_id: value.get("provider_session_id")?.as_str()?.to_owned(),
            })
        });

    let parsed_request = SearchRequest {
        query: query.to_owned(),
        terms,
        limit,
        provider: None,
        history_source: None,
        provider_key: None,
        source_id: None,
        source_format: None,
        source_roots: Vec::new(),
        source_groups: Vec::new(),
        workspace: None,
        since: None,
        primary_only: false,
        content_scope: SearchContentScope::All,
        event_type: None,
        file: None,
        session: None,
        exclude_sessions: Vec::new(),
        events: request
            .get("events")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        include_current_session: false,
        backend: Some(SearchBackend::Lexical),
        semantic_weight: 0.0,
    };
    let plan = ctx_history_read_application::plan_search(
        parsed_request,
        SearchPolicy::lexical_only(ctx_history_read_application::SemanticReason::PolicyDisabled),
    )?;
    let started = Instant::now();
    let query_result = ctx_history_read_application::PinnedHistoryQuery::new(&index, None)
        .search_for_daemon(plan, active_session.as_ref(), &LexicalOnlyPort)
        .map_err(|error| anyhow!("daemon core query failed: {error:#}"))?;
    let query_duration = started.elapsed();
    let command_prefix = request
        .get("command_prefix")
        .and_then(Value::as_str)
        .unwrap_or("ctx");
    let query_arguments = query_command_arguments(&query_result.request);
    let result_scope = if query_result.request.events || query_result.request.session.is_some() {
        "event"
    } else {
        "session"
    };
    let commands = query_result
        .collection
        .result_window
        .hits
        .iter()
        .map(|hit| {
            let event_id = hit.event.event_id;
            let session_id = hit.event.session_id;
            let mut suggested_next_commands = vec![format!(
                "{command_prefix} show event {event_id} --window 10"
            )];
            if result_scope == "session" {
                suggested_next_commands
                    .insert(0, format!("{command_prefix} show session {session_id}"));
            }
            if !query_arguments.is_empty() {
                suggested_next_commands.push(format!(
                    "{command_prefix} search --session {session_id} {query_arguments}"
                ));
            }
            SearchResultCommands {
                suggested_next_commands,
            }
        })
        .collect::<Vec<_>>();
    let generated_at = ctx_history_core::utc_now_rfc3339_millis();
    let freshness_mode = request
        .get("refresh_mode")
        .and_then(Value::as_str)
        .unwrap_or("background");
    let refresh_status = match request.get("refresh_status").and_then(Value::as_str) {
        Some("existing_generation") => "existing_generation",
        Some("daemon_background") => "daemon_background",
        _ if freshness_mode == "off" => "existing_generation",
        _ => "daemon_background",
    };
    let value = ctx_history_read_application::render_search_json(
        ctx_history_read_application::SearchJsonInput {
            provenance: &ArchiveProvenanceMap::default(),
            request: &query_result.request,
            index: &index,
            collection: &query_result.collection,
            filters: &query_result.filters,
            presentations: &query_result.presentations,
            commands: &commands,
            freshness_mode,
            generated_at: &generated_at,
            semantic_fallback_code: None,
            semantic_fallback_detail: None,
            metrics: ctx_history_read_application::SearchRenderMetrics {
                refresh_status,
                refresh_source_count: request
                    .get("refresh_source_count")
                    .and_then(Value::as_u64)
                    .and_then(|count| usize::try_from(count).ok())
                    .unwrap_or(0),
                query_duration,
            },
        },
    )?;
    let delivered_context_bytes = value
        .get("results")
        .and_then(Value::as_array)
        .map(|results| {
            results
                .iter()
                .filter_map(|result| result.get("snippet").and_then(Value::as_str))
                .map(str::len)
                .sum::<usize>()
        });
    let value = if request.get("compact").and_then(Value::as_bool) == Some(true) {
        ctx_history_read_application::CompactPresentationProjection::new(&index, None)
            .project(&value)?
    } else {
        value
    };
    let search_context = if request.get("local_usage_enabled").and_then(Value::as_bool)
        != Some(true)
        || query_result.collection.result_window.hits.is_empty()
    {
        None
    } else {
        let matched_normalized_session_bytes = query_result
            .collection
            .result_window
            .hits
            .iter()
            .map(|hit| hit.event.session_id.as_uuid())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .try_fold(0_usize, |total, session_id| {
                let bytes = index
                    .core_content_bytes_for_session_if_bounded(
                        session_id,
                        MAX_USAGE_CONTEXT_EVENTS_PER_SESSION,
                    )
                    .ok()
                    .flatten()?;
                total.checked_add(bytes)
            });
        delivered_context_bytes.zip(matched_normalized_session_bytes)
    };
    let response = compact_json(json!({
        "ok": true,
        "schema_version": CORE_QUERY_SCHEMA_VERSION,
        "cached": true,
        "generation_id": generation_id,
        "value": value,
        "local_usage": {
            "delivered_context_bytes": search_context.map(|(delivered, _)| delivered),
            "matched_normalized_session_bytes": search_context.map(|(_, matched)| matched),
        },
    }));
    if serde_json::to_vec(&response)?.len() > MAX_CORE_QUERY_RESPONSE_BYTES {
        return Err(anyhow!("daemon core query response is too large"));
    }
    Ok(response)
}

fn query_command_arguments(request: &SearchRequest) -> String {
    let normalized = ctx_history_read_application::NormalizedSearchQuery::from_request(request);
    let mut arguments = normalized
        .terms()
        .iter()
        .map(|term| format!("--term={}", shell_quote_arg(term)))
        .collect::<Vec<_>>();
    if let Some(positional) = normalized.positional() {
        arguments.push(format!("-- {}", shell_quote_arg(positional)));
    }
    arguments.join(" ")
}

fn shell_quote_arg(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '-' | '_' | '.' | '/' | ':' | '@')
        })
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

struct LexicalOnlyPort;

struct LexicalOnlyQuery;

impl HistorySemanticQuery for LexicalOnlyQuery {
    fn prepare_alternative(&mut self, _query: &str) -> Result<Value, HistorySemanticError> {
        Err(HistorySemanticError::failed(
            "semantic retrieval is disabled",
        ))
    }

    fn candidates(
        &mut self,
        _filter: &ctx_history_index::CompiledSearchFilter,
        _candidate_limit: usize,
    ) -> Result<HistorySemanticBatch, HistorySemanticError> {
        Err(HistorySemanticError::failed(
            "semantic retrieval is disabled",
        ))
    }
}

impl HistorySemanticPort for LexicalOnlyPort {
    type Query<'a> = LexicalOnlyQuery;

    fn begin_query<'a>(
        &'a self,
        _index: &'a VerifiedIndex,
    ) -> Result<Self::Query<'a>, HistorySemanticError> {
        Ok(LexicalOnlyQuery)
    }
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

    fn fixture_source() -> SourceKey {
        SourceKey::derive(
            "codex",
            "codex_session_jsonl",
            "session",
            1,
            SourceAnchor::CatalogLineage([7; 32]),
        )
        .unwrap()
    }

    fn fixture_record(
        source: &SourceKey,
        native_session_id: &str,
        sequence: u64,
        body: &str,
    ) -> CoreRecord {
        let native_session_key =
            NativeSessionKey::native_id("session", TypedKey::utf8(native_session_id).unwrap())
                .unwrap();
        let session_id = derive_session_id(SessionIdentityInput {
            source,
            logical_session_kind: "thread",
            native_session_key: &native_session_key,
        })
        .unwrap();
        let native_event_id = NativeItemKey::native_id("message", TypedKey::U64(sequence)).unwrap();
        let event_id = derive_event_id(EventIdentityInput {
            source,
            session_id,
            logical_item_kind: "message",
            native_item_key: &native_event_id,
            subrecord_selector: None,
        })
        .unwrap();
        let mut record = CoreRecord::new_selected(
            event_id,
            session_id,
            source.clone(),
            sequence,
            EventType::Message.as_str(),
            "daemon-core-search-test-v1",
            body,
        )
        .unwrap();
        record.provider_session_id = Some(native_session_id.to_owned());
        record.native_event_id = Some(TypedKey::U64(sequence));
        record.occurred_at_unix_ms = Some(sequence as i64);
        record.role = Some(EventRole::User.as_str().to_owned());
        record.agent_scope = Some(AgentScope::Primary);
        record.validate_contract().unwrap();
        record
    }

    fn publish_generation(temp: &tempfile::TempDir, records: &[(&str, u64, &str)]) -> String {
        let source = fixture_source();
        let root = ctx_history_refresh::source_backed_index_root(temp.path());
        let mut writer = GenerationWriter::open(root, WriterOptions::default())
            .unwrap()
            .into_writer()
            .unwrap();
        writer.begin_source(source.clone()).unwrap();
        for (session, sequence, body) in records {
            writer
                .add_core_record(fixture_record(&source, session, *sequence, body))
                .unwrap();
        }
        let count = records.len() as u64;
        let observation = SourceObservation::new(source, "fixture-v1", vec![1]).unwrap();
        writer
            .certify_source(
                CertifiedSource::certify(
                    observation.clone(),
                    observation,
                    "daemon-core-search-test-parser-v1",
                    [3; 32],
                    ScannedSourceCounts {
                        complete_records: count,
                        retained_records: count,
                        indexed_documents: count,
                        certified_bytes: count * 64,
                        ..ScannedSourceCounts::default()
                    },
                )
                .unwrap(),
            )
            .unwrap();
        writer.commit(|_| true).unwrap().generation_id
    }

    #[test]
    fn unsupported_core_query_requests_fall_back_without_opening_the_index() {
        let temp = tempfile::tempdir().unwrap();
        let response = handle_core_search(
            temp.path(),
            &DaemonSemanticScanCache::default(),
            &json!({
                "schema_version": CORE_QUERY_SCHEMA_VERSION,
                "query": "needle",
                "terms": [],
                "limit": 5,
                "backend": "lexical",
                "has_filters": true,
            }),
        )
        .unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["fallback_local"], true);
        assert_eq!(response["reason"], "request_not_cache_safe");
    }

    #[test]
    fn malformed_core_query_schema_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let error = handle_core_search(
            temp.path(),
            &DaemonSemanticScanCache::default(),
            &json!({"schema_version": CORE_QUERY_SCHEMA_VERSION + 1}),
        )
        .expect_err("incompatible schema must fail closed");
        assert!(error.to_string().contains("schema_version"));
    }

    #[test]
    fn published_generation_is_searched_through_the_cached_index() {
        let temp = tempfile::tempdir().unwrap();
        let root = ctx_history_refresh::source_backed_index_root(temp.path());
        let publication = GenerationWriter::open(root, WriterOptions::default())
            .unwrap()
            .into_writer()
            .unwrap()
            .commit(|_| true)
            .unwrap();
        let response = handle_core_search(
            temp.path(),
            &DaemonSemanticScanCache::default(),
            &json!({
                "schema_version": CORE_QUERY_SCHEMA_VERSION,
                "query": "missing",
                "terms": ["missing"],
                "limit": 5,
                "backend": "lexical",
                "has_filters": false,
                "events": false,
                "compact": false,
            }),
        )
        .unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["cached"], true);
        assert_eq!(response["generation_id"], publication.generation_id);
        assert_eq!(response["value"]["results"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn populated_generation_preserves_renderer_fields_and_excludes_active_session() {
        let temp = tempfile::tempdir().unwrap();
        let generation_id = publish_generation(
            &temp,
            &[
                ("current", 1, "needle in the active session"),
                ("other", 2, "needle in another session"),
            ],
        );
        let response = handle_core_search(
            temp.path(),
            &DaemonSemanticScanCache::default(),
            &json!({
                "schema_version": CORE_QUERY_SCHEMA_VERSION,
                "query": "needle",
                "terms": [],
                "limit": 5,
                "backend": "lexical",
                "has_filters": false,
                "events": false,
                "compact": false,
                "refresh_mode": "off",
                "command_prefix": "ctx --data-root '/tmp/custom root'",
                "active_session": {"provider": "codex", "provider_session_id": "current"},
            }),
        )
        .unwrap();
        let value = &response["value"];
        assert_eq!(response["generation_id"], generation_id);
        assert_eq!(value["freshness"]["mode"], "off");
        assert_eq!(value["freshness"]["status"], "existing_generation");
        assert_eq!(value["results"].as_array().unwrap().len(), 1);
        assert!(value["results"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("another session"));
        let commands = value["results"][0]["suggested_next_commands"]
            .as_array()
            .unwrap();
        assert_eq!(commands.len(), 3);
        assert!(commands[0]
            .as_str()
            .unwrap()
            .starts_with("ctx --data-root '/tmp/custom root' show session "));
        assert!(commands[1]
            .as_str()
            .unwrap()
            .starts_with("ctx --data-root '/tmp/custom root' show event "));
        assert!(commands[2].as_str().unwrap().contains("-- needle"));
        assert!(value["generated_at"].as_str().unwrap().contains('.'));
    }

    #[test]
    fn generation_pointer_change_replaces_the_cached_searcher() {
        let temp = tempfile::tempdir().unwrap();
        let first = publish_generation(&temp, &[("one", 1, "first generation")]);
        let cache = DaemonSemanticScanCache::default();
        let first_response = handle_core_search(
            temp.path(),
            &cache,
            &json!({
                "schema_version": CORE_QUERY_SCHEMA_VERSION,
                "query": "first",
                "terms": [],
                "limit": 5,
                "backend": "lexical",
                "has_filters": false,
                "events": true,
                "compact": false,
            }),
        )
        .unwrap();
        assert_eq!(first_response["generation_id"], first);

        let second = publish_generation(&temp, &[("two", 2, "second generation")]);
        let second_response = handle_core_search(
            temp.path(),
            &cache,
            &json!({
                "schema_version": CORE_QUERY_SCHEMA_VERSION,
                "query": "second",
                "terms": [],
                "limit": 5,
                "backend": "lexical",
                "has_filters": false,
                "events": true,
                "compact": false,
            }),
        )
        .unwrap();
        assert_eq!(second_response["generation_id"], second);
        assert_eq!(
            second_response["value"]["results"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(second_response["value"]["results"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("second generation"));
    }

    #[test]
    fn follow_up_arguments_use_cli_normalization_and_shell_quoting() {
        let request = SearchRequest {
            query: "  std::io  ".to_owned(),
            terms: vec!["   ".to_owned(), "user@host".to_owned()],
            limit: 5,
            provider: None,
            history_source: None,
            provider_key: None,
            source_id: None,
            source_format: None,
            source_roots: Vec::new(),
            source_groups: Vec::new(),
            workspace: None,
            since: None,
            primary_only: false,
            content_scope: SearchContentScope::All,
            event_type: None,
            file: None,
            session: None,
            exclude_sessions: Vec::new(),
            events: false,
            include_current_session: false,
            backend: Some(SearchBackend::Lexical),
            semantic_weight: 0.0,
        };
        assert_eq!(
            query_command_arguments(&request),
            "--term=user@host -- std::io"
        );
        assert_eq!(shell_quote_arg(""), "''");
        assert_eq!(shell_quote_arg("two words"), "'two words'");
    }

    #[test]
    fn scheduled_background_refresh_preserves_mode_and_existing_generation_status() {
        let temp = tempfile::tempdir().unwrap();
        let _generation = publish_generation(
            &temp,
            &[("scheduled-parity-session", 1, "scheduled mode needle")],
        );
        let cache = DaemonSemanticScanCache::default();
        let response = handle_core_search(
            temp.path(),
            &cache,
            &json!({
                "schema_version": CORE_QUERY_SCHEMA_VERSION,
                "query": "scheduled",
                "terms": [],
                "limit": 5,
                "backend": "lexical",
                "has_filters": false,
                "events": true,
                "compact": false,
                "refresh_mode": "background",
                "refresh_status": "existing_generation",
            }),
        )
        .unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["value"]["freshness"]["mode"], "background");
        assert_eq!(
            response["value"]["freshness"]["status"],
            "existing_generation"
        );
        assert_eq!(response["value"]["freshness"]["source_count"], 0);
    }
}

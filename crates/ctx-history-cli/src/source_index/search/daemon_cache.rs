use std::{
    path::Path,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    config,
    local_usage::{CliUsage, ResultObservationAction, SearchContextObservation},
    ui::{canonical_human_output_bytes, Document, Ui},
    SearchExecutionObservation, SearchFailurePhase, SearchRefreshStatus,
};
use ctx_history_read_application::SearchBackend;

use super::{
    render_search_document, search_refresh_status, RefreshArg, SourceSearchFailure,
    SourceSearchRequest, SourceSearchResult,
};

pub(super) fn daemon_cached_lexical_search(
    request: &SourceSearchRequest,
    requested_backend: SearchBackend,
    data_root: &Path,
    json_output: bool,
    verbose: bool,
    config: &config::AppConfig,
    refresh_mode: RefreshArg,
) -> SourceSearchResult<Option<(Value, SearchContextObservation)>> {
    if !config.daemon.enabled || !ctx_daemon_cli::persistent_daemon_owner_is_active(data_root) {
        return Ok(None);
    }
    let has_filters = request.provider.is_some()
        || request.history_source.is_some()
        || request.provider_key.is_some()
        || request.source_id.is_some()
        || request.source_format.is_some()
        || !request.source_roots.is_empty()
        || !request.source_groups.is_empty()
        || request.workspace.is_some()
        || request.since.is_some()
        || request.primary_only
        || request.content_scope != ctx_history_index::SearchContentScope::All
        || request.event_type.is_some()
        || request.file.is_some()
        || request.session.is_some()
        || !request.exclude_sessions.is_empty()
        || request.include_current_session;
    // `None` means the policy's default backend. The normal CLI default is
    // lexical, so keep that path eligible for the daemon cache as well.
    if has_filters || verbose || requested_backend != SearchBackend::Lexical {
        return Ok(None);
    }
    let (admit_background_refresh, refresh_status) = daemon_refresh_contract(config, refresh_mode);
    let refresh_response = if admit_background_refresh {
        ctx_daemon_cli::daemon_source_refresh_request(
            data_root,
            serde_json::json!({
                "schema_version": 1,
                "op": "source_refresh_request",
                "mode": "background",
                "refresh_intent": {"kind": "automatic_maintenance"},
                "trigger": "search",
            }),
            Duration::from_millis(50),
            512 * 1024,
        )
        .ok()
        .flatten()
    } else {
        None
    };
    let refresh_source_count = refresh_response.as_ref().and_then(|response| {
        response
            .pointer("/progress/total_sources")
            .or_else(|| response.get("source_count"))
            .and_then(Value::as_u64)
    });
    if admit_background_refresh
        && !refresh_response.as_ref().is_some_and(|response| {
            response.get("ok").and_then(Value::as_bool) == Some(true)
                && response
                    .get("request_state")
                    .and_then(Value::as_str)
                    .is_some_and(|state| state != "failed")
        })
    {
        return Ok(None);
    }
    let response = ctx_daemon_cli::daemon_source_refresh_request(
        data_root,
        serde_json::json!({
            "op": "core_search",
            "schema_version": 1,
            "query": request.query,
            "terms": request.terms,
            "limit": request.limit,
            "events": request.events,
            "backend": "lexical",
            "has_filters": false,
            "compact": !json_output,
            "refresh_mode": refresh_mode.as_str(),
            "refresh_status": refresh_status,
            "command_prefix": crate::source_index::render::follow_up_command_prefix(data_root),
            "local_usage_enabled": config.local_usage.enabled,
            "active_session": (!request.include_current_session)
                .then(crate::source_index::detected_active_session)
                .flatten()
                .map(|session| serde_json::json!({
                    "provider": session.provider,
                    "provider_session_id": session.provider_session_id,
                })),
            "refresh_source_count": refresh_source_count,
        }),
        Duration::from_millis(100),
        8 * 1024 * 1024,
    );
    let Ok(Some(response)) = response else {
        return Ok(None);
    };
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    let Some(value) = response.get("value").cloned() else {
        return Ok(None);
    };
    let context = response
        .get("local_usage")
        .and_then(|usage| {
            SearchContextObservation::complete(
                usage
                    .get("delivered_context_bytes")?
                    .as_u64()?
                    .try_into()
                    .ok()?,
                usage
                    .get("matched_normalized_session_bytes")?
                    .as_u64()?
                    .try_into()
                    .ok()?,
            )
        })
        .unwrap_or_else(SearchContextObservation::unavailable);
    Ok(Some((value, context)))
}

fn daemon_refresh_contract(
    config: &config::AppConfig,
    refresh_mode: RefreshArg,
) -> (bool, &'static str) {
    match refresh_mode {
        RefreshArg::Background if config.scheduled_indexing => (false, "existing_generation"),
        RefreshArg::Background => (true, "daemon_background"),
        RefreshArg::Off | RefreshArg::Wait => (false, "existing_generation"),
    }
}

pub(super) fn render_daemon_cached_search(
    value: Value,
    json_output: bool,
    verbose: bool,
    local_usage: &mut CliUsage,
    ui: &mut Ui,
    observation: &mut SearchExecutionObservation,
    search_context: SearchContextObservation,
) -> SourceSearchResult<()> {
    let result_count = value
        .get("results")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    observation.backend_effective = Some(SearchBackend::Lexical);
    observation.result_count = Some(result_count as u64);
    observation.citation_count = Some(result_count as u64);
    observation.zero_result = Some(result_count == 0);
    observation.has_indexed_content_after = value
        .pointer("/retrieval/indexed_documents")
        .and_then(Value::as_u64)
        .map(|count| count > 0);
    let freshness = value.get("freshness");
    observation.refresh_status = freshness
        .and_then(|freshness| freshness.get("status"))
        .and_then(Value::as_str)
        .map(search_refresh_status)
        .or(Some(SearchRefreshStatus::DaemonBackground));
    observation.refresh_source_count = freshness
        .and_then(|freshness| freshness.get("source_count"))
        .and_then(Value::as_u64);
    observation.failure_phase = Some(SearchFailurePhase::Render);
    let started = Instant::now();
    let (bytes, output) = if json_output {
        let mut bytes = serde_json::to_vec_pretty(&value).map_err(anyhow::Error::new)?;
        bytes.push(b'\n');
        (bytes.len(), RenderedCachedOutput::Json(bytes))
    } else {
        let document = render_search_document(&value, verbose, ui.stdout_context());
        let bytes = canonical_human_output_bytes(|context| {
            render_search_document(&value, verbose, context)
        });
        (bytes, RenderedCachedOutput::Human(document))
    };
    observation.render_duration = Some(started.elapsed());
    let output_started = Instant::now();
    match output {
        RenderedCachedOutput::Json(bytes) => ui.write_stdout_bytes(&bytes),
        RenderedCachedOutput::Human(document) => ui.write_stdout(&document),
    }
    .map_err(SourceSearchFailure::from)?;
    observation.output_duration = Some(output_started.elapsed());
    observation.failure_phase = None;
    local_usage.set_result_observation(ResultObservationAction::Search, result_count, 0);
    local_usage.set_search_context_observation(search_context);
    local_usage.set_measured_output_bytes(bytes);
    Ok(())
}

enum RenderedCachedOutput {
    Json(Vec<u8>),
    Human(Document),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::AppConfig, HistoryCliConfig};

    fn config(scheduled_indexing: bool) -> AppConfig {
        AppConfig::from_snapshot(HistoryCliConfig {
            daemon_enabled: true,
            scheduled_indexing,
            semantic_search_enabled: false,
            semantic_executor: ctx_daemon_cli::SemanticEmbeddingExecutorConfig::builtin(),
            local_usage_enabled: false,
            automatic_provider_discovery: true,
            provider_roots: Vec::new(),
        })
    }

    #[test]
    fn scheduled_background_search_uses_existing_generation_without_refresh_admission() {
        assert_eq!(
            daemon_refresh_contract(&config(true), RefreshArg::Background),
            (false, "existing_generation")
        );
        assert_eq!(
            daemon_refresh_contract(&config(false), RefreshArg::Background),
            (true, "daemon_background")
        );
    }

    #[cfg(unix)]
    #[test]
    fn scheduled_background_search_socket_preserves_background_mode_and_existing_generation() {
        use std::{
            fs,
            io::{Read, Write},
            os::unix::{fs::PermissionsExt, net::UnixListener},
            thread,
        };

        let temp = tempfile::Builder::new()
            .prefix("ctx-sc-")
            .tempdir_in(fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let _owner = ctx_daemon_cli::DaemonLock::acquire(temp.path())
            .unwrap()
            .expect("persistent daemon lock");
        let daemon_root = temp.path().join("daemon");
        fs::create_dir_all(&daemon_root).unwrap();
        fs::set_permissions(&daemon_root, fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = daemon_root.join("scheduled-parity.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let token = "scheduled-parity-test-token-0123456789012345";
        let endpoint = daemon_root.join("source-refresh-endpoint.json");
        fs::write(
            &endpoint,
            serde_json::json!({
                "schema_version": 1,
                "transport": "unix",
                "path": socket_path,
                "token": token,
                "pid": std::process::id(),
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).unwrap();
            let request: Value = serde_json::from_str(raw.trim()).unwrap();
            assert_eq!(request["op"], "core_search");
            assert_eq!(request["refresh_mode"], "background");
            assert_eq!(request["refresh_status"], "existing_generation");
            let response = serde_json::json!({
                "ok": true,
                "cached": true,
                "value": {
                    "freshness": {
                        "mode": request["refresh_mode"],
                        "status": request["refresh_status"],
                        "source_count": 0,
                    },
                    "results": [],
                }
            });
            writeln!(stream, "{response}").unwrap();
        });

        let request = SourceSearchRequest {
            query: "std::io".to_owned(),
            terms: Vec::new(),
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
            content_scope: ctx_history_index::SearchContentScope::All,
            event_type: None,
            file: None,
            session: None,
            exclude_sessions: Vec::new(),
            include_current_session: false,
            events: false,
            backend: Some(SearchBackend::Lexical),
            semantic_weight: 0.0,
        };
        let (value, _) = daemon_cached_lexical_search(
            &request,
            SearchBackend::Lexical,
            temp.path(),
            true,
            false,
            &config(true),
            RefreshArg::Background,
        )
        .unwrap()
        .expect("cached scheduled search response");
        server.join().unwrap();

        assert_eq!(value["freshness"]["mode"], "background");
        assert_eq!(value["freshness"]["status"], "existing_generation");
    }

    #[cfg(unix)]
    #[test]
    fn finite_worker_lock_skips_daemon_search_cache_ipc() {
        use std::{
            fs,
            os::unix::{fs::PermissionsExt, net::UnixListener},
        };

        let temp = tempfile::Builder::new()
            .prefix("ctx-fw-")
            .tempdir_in(fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let _finite_owner = ctx_daemon_cli::DaemonLock::acquire_for_finite_worker(temp.path())
            .unwrap()
            .expect("finite worker daemon lock");
        let daemon_root = temp.path().join("daemon");
        fs::create_dir_all(&daemon_root).unwrap();
        fs::set_permissions(&daemon_root, fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = daemon_root.join("finite-search.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = daemon_root.join("source-refresh-endpoint.json");
        fs::write(
            &endpoint,
            serde_json::json!({
                "schema_version": 1,
                "transport": "unix",
                "path": socket_path,
                "token": "finite-search-test-token-0123456789012345",
                "pid": std::process::id(),
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();

        let request = SourceSearchRequest {
            query: "std::io".to_owned(),
            terms: Vec::new(),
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
            content_scope: ctx_history_index::SearchContentScope::All,
            event_type: None,
            file: None,
            session: None,
            exclude_sessions: Vec::new(),
            include_current_session: false,
            events: false,
            backend: Some(SearchBackend::Lexical),
            semantic_weight: 0.0,
        };
        let result = daemon_cached_lexical_search(
            &request,
            SearchBackend::Lexical,
            temp.path(),
            true,
            false,
            &config(true),
            RefreshArg::Background,
        )
        .unwrap();
        assert!(result.is_none());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "lexical search cache must not contact a finite worker's source-refresh socket"
        );
    }

    #[test]
    fn resolved_non_lexical_backends_are_not_admitted_to_lexical_cache() {
        let request = SourceSearchRequest {
            query: "std::io".to_owned(),
            terms: Vec::new(),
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
            content_scope: ctx_history_index::SearchContentScope::All,
            event_type: None,
            file: None,
            session: None,
            exclude_sessions: Vec::new(),
            include_current_session: false,
            events: false,
            backend: None,
            semantic_weight: 0.35,
        };
        let temp = tempfile::tempdir().unwrap();
        let result = daemon_cached_lexical_search(
            &request,
            SearchBackend::Hybrid,
            temp.path(),
            true,
            false,
            &config(false),
            RefreshArg::Off,
        )
        .unwrap();
        assert!(result.is_none());
    }
}

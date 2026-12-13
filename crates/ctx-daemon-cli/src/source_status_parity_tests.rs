use super::*;
use ctx_history_core::{
    derive_event_id, derive_session_id, CertifiedSource, CoreRecord, EventIdentityInput, EventRole,
    EventType, NativeItemKey, NativeSessionKey, ScannedSourceCounts, SessionIdentityInput,
    SourceAnchor, SourceKey, SourceObservation, TypedKey,
};
use ctx_history_index::{GenerationWriter, WriterOptions};

#[cfg(unix)]
use std::{
    io::{Read, Write},
    os::unix::net::UnixListener,
    thread,
};

fn populated_core_publication_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    #[cfg(unix)]
    let temp = tempfile::Builder::new()
        .prefix("ctx-sp-")
        .tempdir_in(std::fs::canonicalize("/tmp").unwrap())
        .unwrap();
    #[cfg(not(unix))]
    let temp = tempfile::tempdir().unwrap();
    let data_root = temp.path().join("data");
    let source = SourceKey::derive(
        "codex",
        "codex_session_jsonl",
        "status-parity-session",
        1,
        SourceAnchor::CatalogLineage([21; 32]),
    )
    .unwrap();
    let native_session_key =
        NativeSessionKey::native_id("session", TypedKey::utf8("status-parity-session").unwrap())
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
        "status-parity-test-v1",
        "status parity needle",
    )
    .unwrap();
    record.provider_session_id = Some("status-parity-session".to_owned());
    record.native_event_id = Some(TypedKey::U64(1));
    record.occurred_at_unix_ms = Some(1);
    record.role = Some(EventRole::User.as_str().to_owned());
    record.validate_contract().unwrap();

    let root = ctx_history_refresh::source_backed_index_root(&data_root);
    let mut writer = GenerationWriter::open(root, WriterOptions::default())
        .unwrap()
        .into_writer()
        .unwrap();
    writer.begin_source(source.clone()).unwrap();
    writer.add_core_record(record).unwrap();
    let observation = SourceObservation::new(source, "status-parity-fixture-v1", vec![2]).unwrap();
    writer
        .certify_source(
            CertifiedSource::certify(
                observation.clone(),
                observation,
                "status-parity-parser-v1",
                [5; 32],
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
    (temp, data_root)
}

#[test]
fn populated_status_matches_cold_read_when_daemon_cache_is_unreachable() {
    let (_temp, data_root) = populated_core_publication_fixture();
    let mut cold_config = DaemonRuntimeConfig::default();
    cold_config.daemon.enabled = false;
    let cold = source_epoch_status_report(&data_root, &cold_config).unwrap();
    let warm = source_epoch_status_report(&data_root, &DaemonRuntimeConfig::default()).unwrap();

    assert_eq!(cold.indexed_items, warm.indexed_items);
    assert_eq!(cold.indexed_sessions, warm.indexed_sessions);
    assert_eq!(cold.indexed_events, warm.indexed_events);
    assert_eq!(cold.indexed_sources, warm.indexed_sources);
    assert_eq!(cold.health, warm.health);
    for key in ["lexical", "history_epoch", "semantic", "catalog"] {
        assert_eq!(cold.report[key], warm.report[key], "status field {key}");
    }
}

#[cfg(unix)]
#[test]
fn populated_status_matches_a_live_daemon_ipc_snapshot() {
    let (_temp, data_root) = populated_core_publication_fixture();
    let mut cold_config = DaemonRuntimeConfig::default();
    cold_config.daemon.enabled = false;
    let cold = source_epoch_status_report(&data_root, &cold_config).unwrap();
    let cold_health = cold.health.as_ref().expect("populated status health");
    let daemon_root = ctx_daemon_runtime::daemon_root_path(&data_root);
    std::fs::create_dir_all(&daemon_root).unwrap();
    let _owner = ctx_daemon_runtime::DaemonLock::acquire(&data_root)
        .unwrap()
        .expect("persistent daemon lock");
    let socket_path = daemon_root.join("status-parity.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let endpoint = ctx_daemon_service::DaemonQueryEndpoint::Unix {
        path: socket_path,
        token: "status-parity-test-token-0123456789012345".to_owned(),
    };
    ctx_daemon_service::testing::write_daemon_service_endpoint(
        &data_root,
        ctx_daemon_service::DaemonIpcService::SourceRefresh,
        &endpoint,
    )
    .unwrap();
    let response = serde_json::json!({
        "ok": true,
        "cached": true,
        "schema_version": 1,
        "generation_id": cold.report["lexical"]["generation_id"],
        "lexical": cold.report["lexical"],
        "metadata": {
            "indexed_items": cold.indexed_items,
            "indexed_sessions": cold.indexed_sessions,
            "indexed_events": cold.indexed_events,
            "indexed_sources": cold.indexed_sources,
            "semantic_documents": 1,
            "archive_sources_only": cold.archive_sources_only,
            "health": {
                "contributing_agent_histories": cold_health.contributing_agent_histories,
                "sessions": cold_health.sessions,
                "messages": cold_health.messages,
                "tool_calls": cold_health.tool_calls,
                "processed": cold_health.data.processed,
            },
        }
    });
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        stream.read_to_string(&mut request).unwrap();
        assert!(request.contains("core_status"));
        writeln!(stream, "{}", response).unwrap();
    });
    // Remove on-disk lexical index so a silent fallback to disk would fail.
    std::fs::remove_dir_all(ctx_history_refresh::source_backed_index_root(&data_root)).unwrap();
    let warm = source_epoch_status_report(&data_root, &DaemonRuntimeConfig::default()).unwrap();
    server.join().unwrap();

    assert_eq!(cold.indexed_items, warm.indexed_items);
    assert_eq!(cold.indexed_sessions, warm.indexed_sessions);
    assert_eq!(cold.indexed_events, warm.indexed_events);
    assert_eq!(cold.indexed_sources, warm.indexed_sources);
    assert_eq!(cold.health, warm.health);
    for key in ["lexical", "history_epoch", "catalog", "semantic"] {
        assert_eq!(cold.report[key], warm.report[key], "status field {key}");
    }
}

#[cfg(unix)]
#[test]
fn populated_status_does_not_probe_finite_worker_socket() {
    let (_temp, data_root) = populated_core_publication_fixture();
    let daemon_root = ctx_daemon_runtime::daemon_root_path(&data_root);
    std::fs::create_dir_all(&daemon_root).unwrap();
    let _finite_owner = ctx_daemon_runtime::DaemonLock::acquire_for_finite_worker(&data_root)
        .unwrap()
        .expect("finite worker daemon lock");
    let socket_path = daemon_root.join("finite-status.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = ctx_daemon_service::DaemonQueryEndpoint::Unix {
        path: socket_path,
        token: "finite-status-test-token-0123456789012345".to_owned(),
    };
    ctx_daemon_service::testing::write_daemon_service_endpoint(
        &data_root,
        ctx_daemon_service::DaemonIpcService::SourceRefresh,
        &endpoint,
    )
    .unwrap();

    let status = source_epoch_status_report(&data_root, &DaemonRuntimeConfig::default()).unwrap();
    assert_eq!(status.indexed_events, Some(1));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "status read must not contact a finite worker's source-refresh socket"
    );
}

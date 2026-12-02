//! Regression tests covering review findings #2-#7 for live JSONL append
//! isolation: sibling churn, explicit Codex rollout route, fail-closed staged
//! deletions and mid-capture aliases, relative leaf unlink classification,
//! OMP pending title-slot masking + idle cache sync, and unobserved quarantined
//! leaf presence fencing.

use std::{
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use ctx_history_core::CaptureProvider;
use ctx_history_index::{VerifiedIndex, WriterOptions};
use ctx_history_provider_runtime::{
    set_after_jsonl_append_observation_route_binding_hook,
    set_before_jsonl_terminal_physical_revalidation_hook, track_jsonl_prefix_hash_bytes,
};
use serde_json::{json, Value};

use crate::{
    fixture_provider_source_at, refresh_source_backed_generation,
    register_landed_source_backed_route, ProviderImportSupport, SourceBackedCoordinatorError,
    SourceBackedCoordinatorResult, SourceBackedProviderRegistry, SourceBackedReconciliationDemand,
    SourceBackedRefreshExecutor, SourceBackedRefreshReceipt, SourceBackedRefreshScope,
    SourceBackedRouteSelection, SourceBackedSourceFailureClass,
};

const PI_SOURCE_FORMAT: &str = "pi_session_jsonl";
const CLAUDE_SOURCE_FORMAT: &str = "claude_projects_jsonl_tree";
const CODEX_TREE_SOURCE_FORMAT: &str = "codex_session_jsonl_tree";
const CODEX_EXPLICIT_SOURCE_FORMAT: &str = "codex_session_jsonl";
const OMP_TITLE_SLOT_BYTES: usize = 256;

fn writer_options() -> WriterOptions {
    WriterOptions {
        indexer_threads: 1,
        memory_bytes: 15_000_000,
    }
}

fn registry_for_selection(
    provider: CaptureProvider,
    source_format: &'static str,
    root: &Path,
    selection: SourceBackedRouteSelection,
) -> SourceBackedProviderRegistry {
    let mut registry = SourceBackedProviderRegistry::new();
    register_landed_source_backed_route(
        &mut registry,
        fixture_provider_source_at(provider, source_format, ProviderImportSupport::Native, root),
        selection,
    )
    .unwrap();
    assert_eq!(registry.routes().len(), 1);
    registry
}

fn registry_for(
    provider: CaptureProvider,
    source_format: &'static str,
    root: &Path,
) -> SourceBackedProviderRegistry {
    registry_for_selection(
        provider,
        source_format,
        root,
        SourceBackedRouteSelection::Automatic,
    )
}

fn refresh(
    index: &Path,
    registry: &SourceBackedProviderRegistry,
    incremental: bool,
) -> SourceBackedCoordinatorResult<SourceBackedRefreshReceipt> {
    if incremental {
        SourceBackedRefreshExecutor::new(registry.clone(), writer_options())
            .refresh_scope_with_detailed_progress_and_reconciliation(
                index,
                SourceBackedRefreshScope::All,
                SourceBackedReconciliationDemand::Incremental,
                |_| Ok(()),
            )
    } else {
        refresh_source_backed_generation(index, registry, writer_options())
    }
}

fn write_jsonl(path: &Path, rows: &[Value]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();
}

fn append_jsonl(path: &Path, row: &Value) {
    let mut line = serde_json::to_vec(row).unwrap();
    line.push(b'\n');
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(&line).unwrap();
    file.flush().unwrap();
}

fn write_zstd_jsonl(path: &Path, rows: &[Value]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    let compressed = zstd::stream::encode_all(bytes.as_slice(), 1).unwrap();
    fs::write(path, compressed).unwrap();
}

fn indexed_bodies(index: &Path, provider: CaptureProvider, session_id: &str) -> Vec<String> {
    let Ok(verified) = VerifiedIndex::open_pinned(index) else {
        return Vec::new();
    };
    let mut records = verified
        .try_manifest()
        .unwrap()
        .sources
        .iter()
        .filter(|source| source.observation().source().provider() == provider.as_str())
        .flat_map(|source| {
            verified
                .core_source_event_page(source.observation().source(), None, 64)
                .unwrap()
                .items
                .into_iter()
                .map(|item| item.core_record)
        })
        .filter(|record| record.provider_session_id.as_deref() == Some(session_id))
        .collect::<Vec<_>>();
    records.sort_by_key(|record| record.event_sequence);
    records
        .into_iter()
        .filter_map(|record| record.content.normalized_body)
        .collect()
}

fn pi_header(session_id: &str) -> Value {
    json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": "2026-08-18T01:00:00Z",
        "cwd": "/repo/app",
    })
}

fn pi_message(entry_id: &str, body: &str) -> Value {
    json!({
        "type": "message",
        "id": entry_id,
        "timestamp": "2026-08-18T01:00:01Z",
        "message": { "role": "user", "content": body },
    })
}

fn omp_title_slot(title: &str) -> Vec<u8> {
    let prefix = format!(
        r#"{{"type":"title","v":1,"title":"{title}","updatedAt":"2026-08-18T01:00:00Z","source":"auto","pad":""#
    );
    let suffix = "\"}\n";
    let pad_len = OMP_TITLE_SLOT_BYTES
        .checked_sub(prefix.len() + suffix.len())
        .expect("title fits in 256-byte OMP title slot");
    let mut slot = Vec::with_capacity(OMP_TITLE_SLOT_BYTES);
    slot.extend_from_slice(prefix.as_bytes());
    slot.resize(slot.len() + pad_len, b' ');
    slot.extend_from_slice(suffix.as_bytes());
    assert_eq!(slot.len(), OMP_TITLE_SLOT_BYTES);
    slot
}

fn overwrite_omp_title(path: &Path, title: &str) {
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&omp_title_slot(title)).unwrap();
    file.flush().unwrap();
}

fn codex_session_meta(session_id: &str) -> Value {
    json!({
        "timestamp": "2026-08-18T01:00:00Z",
        "type": "session_meta",
        "payload": {
            "id": session_id,
            "timestamp": "2026-08-18T01:00:00Z",
            "cwd": "/repo/app",
            "originator": "codex-cli",
            "cli_version": "0.200.0",
            "source": "cli",
            "model_provider": "openai",
        },
    })
}

fn codex_message(body: &str) -> Value {
    json!({
        "timestamp": "2026-08-18T01:00:01Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": body }],
        },
    })
}

fn claude_message(session_id: &str, uuid: &str, body: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "sessionId": session_id,
        "timestamp": "2026-08-18T01:00:01Z",
        "message": { "role": "user", "content": body },
    })
}

fn assert_safe_source_changed_failure(
    result: SourceBackedCoordinatorResult<SourceBackedRefreshReceipt>,
    index: &Path,
    expected_generation: Option<&str>,
    label: &str,
) {
    match result {
        Ok(receipt) => {
            assert_eq!(
                receipt.failed_routes.len(),
                1,
                "{label}: expected carried route failure, got {receipt:?}"
            );
            assert_eq!(
                receipt.failed_routes[0].class,
                SourceBackedSourceFailureClass::SourceChanged,
                "{label}: unexpected failure class {receipt:?}"
            );
            if let Some(expected_generation) = expected_generation {
                assert_eq!(
                    receipt.commit.generation_id, expected_generation,
                    "{label}: generation must not advance on SourceChanged"
                );
            }
        }
        Err(SourceBackedCoordinatorError::NoUsableSourceRoutes { failed_routes }) => {
            assert_eq!(failed_routes.len(), 1, "{label}: {failed_routes:?}");
            assert_eq!(
                failed_routes[0].class,
                SourceBackedSourceFailureClass::SourceChanged,
                "{label}: unexpected failure class {failed_routes:?}"
            );
            if expected_generation.is_none() {
                assert!(
                    VerifiedIndex::open_pinned(index).is_err(),
                    "{label}: cold SourceChanged must not publish an index"
                );
            }
        }
        Err(SourceBackedCoordinatorError::Index(
            ctx_history_index::IndexError::SourceInvalidated(_),
        )) => {
            if let Some(expected_generation) = expected_generation {
                assert_eq!(
                    VerifiedIndex::open_pinned(index).unwrap().generation_id(),
                    expected_generation,
                    "{label}: generation must not advance on SourceInvalidated"
                );
            } else {
                assert!(
                    VerifiedIndex::open_pinned(index).is_err(),
                    "{label}: cold SourceInvalidated must not publish an index"
                );
            }
        }
        Err(other) => panic!("{label}: expected SourceChanged failure, got {other:?}"),
    }
}

/// Finding #2: continuous sibling `sessions-index.json` atomic `tmp`+`rename`
/// and transient `.lock`/`.tmp` churn must not fail live Claude, Codex, or Pi
/// refreshes with `SourceChanged` or `InvalidSource`.
#[test]
fn claude_codex_pi_sibling_sessions_index_atomic_rename_and_tmp_churn_do_not_fail_live_refresh() {
    // 1. Claude
    {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("projects");
        let index = temp.path().join("index");
        let project = root.join("proj-a");
        let live = project.join("live-session.jsonl");
        let peer = project.join("peer-session.jsonl");
        write_jsonl(
            &live,
            &[claude_message("live-session", "u1", "claude live 1")],
        );
        write_jsonl(
            &peer,
            &[claude_message("peer-session", "p1", "claude peer 1")],
        );
        fs::write(project.join("sessions-index.json"), b"{\"version\":1}\n").unwrap();
        let registry = registry_for(CaptureProvider::Claude, CLAUDE_SOURCE_FORMAT, &root);
        refresh(&index, &registry, true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let project_writer = project.clone();
        let live_writer = live.clone();
        let writer =
            std::thread::spawn(move || {
                let mut seq = 0_u64;
                while !stop_writer.load(Ordering::Relaxed) {
                    let tmp = project_writer.join(format!("sessions-index.json.tmp.{seq}"));
                    let target = project_writer.join("sessions-index.json");
                    if fs::write(&tmp, format!("{{\"version\":1,\"seq\":{seq}}}\n")).is_ok() {
                        let _ = fs::rename(&tmp, &target);
                    }
                    let lock = project_writer.join(format!("write-{seq}.lock"));
                    if fs::write(&lock, b"1").is_ok() {
                        let _ = fs::remove_file(&lock);
                    }
                    if seq.is_multiple_of(4) {
                        let _ = OpenOptions::new().append(true).open(&live_writer).and_then(
                            |mut file| {
                                writeln!(
                                    file,
                                    "{}",
                                    claude_message(
                                        "live-session",
                                        &format!("u-churn-{seq}"),
                                        &format!("claude live churn {seq}")
                                    )
                                )
                            },
                        );
                    }
                    seq = seq.saturating_add(1);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });

        append_jsonl(
            &peer,
            &claude_message("peer-session", "p2", "claude peer 2"),
        );
        for _ in 0..8 {
            let receipt = refresh(&index, &registry, true).unwrap();
            assert!(receipt.failed_routes.is_empty(), "{receipt:?}");
            assert!(receipt.logical_source_failures.is_empty(), "{receipt:?}");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();

        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Claude, "peer-session"),
            vec!["claude peer 1", "claude peer 2"]
        );
    }

    // 2. Codex & Pi
    for (provider, format) in [
        (CaptureProvider::Codex, CODEX_TREE_SOURCE_FORMAT),
        (CaptureProvider::Pi, PI_SOURCE_FORMAT),
    ] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let dir = root.join("2026/08/18");
        let (live, peer, peer_id) = match provider {
            CaptureProvider::Codex => {
                let live_id = "019fb000-0000-7000-8000-000000002001";
                let peer_id = "019fb000-0000-7000-8000-000000002002";
                let live = dir.join(format!("rollout-2026-08-18T01-00-00-{live_id}.jsonl"));
                let peer = dir.join(format!("rollout-2026-08-18T01-00-00-{peer_id}.jsonl"));
                write_jsonl(
                    &live,
                    &[codex_session_meta(live_id), codex_message("live 1")],
                );
                write_jsonl(
                    &peer,
                    &[codex_session_meta(peer_id), codex_message("peer 1")],
                );
                (live, peer, peer_id)
            }
            CaptureProvider::Pi => {
                let live = dir.join("live.jsonl");
                let peer = dir.join("peer.jsonl");
                write_jsonl(&live, &[pi_header("pi-live"), pi_message("l1", "live 1")]);
                write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer 1")]);
                (live, peer, "pi-peer")
            }
            _ => unreachable!(),
        };
        let registry = registry_for(provider, format, &root);
        refresh(&index, &registry, true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let dir_writer = dir.clone();
        let live_writer = live.clone();
        let writer = std::thread::spawn(move || {
            let mut seq = 0_u64;
            while !stop_writer.load(Ordering::Relaxed) {
                let tmp = dir_writer.join(format!("sessions-index.json.tmp.{seq}"));
                let target = dir_writer.join("sessions-index.json");
                if fs::write(&tmp, format!("{{\"seq\":{seq}}}\n")).is_ok() {
                    let _ = fs::rename(&tmp, &target);
                }
                if seq.is_multiple_of(4) {
                    let row = match provider {
                        CaptureProvider::Codex => codex_message(&format!("live churn {seq}")),
                        CaptureProvider::Pi => {
                            pi_message(&format!("l-churn-{seq}"), &format!("live churn {seq}"))
                        }
                        _ => unreachable!(),
                    };
                    let _ = OpenOptions::new()
                        .append(true)
                        .open(&live_writer)
                        .and_then(|mut file| writeln!(file, "{row}"));
                }
                seq = seq.saturating_add(1);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });

        match provider {
            CaptureProvider::Codex => append_jsonl(&peer, &codex_message("peer 2")),
            CaptureProvider::Pi => append_jsonl(&peer, &pi_message("p2", "peer 2")),
            _ => unreachable!(),
        }
        for _ in 0..6 {
            let receipt = refresh(&index, &registry, true).unwrap();
            assert!(
                receipt.failed_routes.is_empty(),
                "provider={provider:?}: {receipt:?}"
            );
            assert!(
                receipt.logical_source_failures.is_empty(),
                "provider={provider:?}: {receipt:?}"
            );
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();

        assert_eq!(
            indexed_bodies(&index, provider, peer_id),
            vec!["peer 1", "peer 2"]
        );
    }
}

/// Finding #3: explicit Codex single-file rollout route (`codex_session_jsonl`)
/// publishes its frozen prefix under mid-capture live appends without failing
/// `SourceChanged`.
#[test]
fn codex_explicit_session_route_live_append_publishes_frozen_prefix() {
    let session_id = "019fb000-0000-7000-8000-000000003001";
    for warm in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let file = temp
            .path()
            .join(format!("rollout-2026-08-18T01-00-00-{session_id}.jsonl"));
        let index = temp.path().join("index");
        write_jsonl(
            &file,
            &[
                codex_session_meta(session_id),
                codex_message("explicit first"),
            ],
        );
        let registry = registry_for_selection(
            CaptureProvider::Codex,
            CODEX_EXPLICIT_SOURCE_FORMAT,
            &file,
            SourceBackedRouteSelection::ExplicitManual,
        );
        if warm {
            let cold = refresh(&index, &registry, true).unwrap();
            assert!(cold.failed_routes.is_empty(), "{cold:?}");
        }

        append_jsonl(&file, &codex_message("explicit second"));
        let file_clone = file.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(file.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            append_jsonl(&file_clone, &codex_message("explicit third"));
        });

        let receipt = refresh(&index, &registry, true).unwrap();
        assert!(
            fired.load(Ordering::SeqCst),
            "warm={warm}: hook did not fire"
        );
        assert!(receipt.failed_routes.is_empty(), "warm={warm}: {receipt:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Codex, session_id),
            vec!["explicit first", "explicit second"]
        );

        let recovered = refresh(&index, &registry, true).unwrap();
        assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Codex, session_id),
            vec!["explicit first", "explicit second", "explicit third"]
        );
    }
}

/// Finding #4a: in Pi, when a deletion is staged, a newly appearing `.jsonl`
/// whose identity cannot be proven distinct (0 bytes, incomplete header, or
/// unreadable) must fail closed so the deleted session is never falsely dropped.
/// When no deletion is staged, a new 0-byte `.jsonl` must not block healthy peers.
#[test]
fn pi_staged_deletion_fails_closed_on_new_incomplete_or_unreadable_jsonl_candidate() {
    #[derive(Clone, Copy, Debug)]
    enum UnidentifiedKind {
        Empty,
        IncompleteHeader,
        #[cfg(unix)]
        Unreadable,
    }

    let cases = [
        UnidentifiedKind::Empty,
        UnidentifiedKind::IncompleteHeader,
        #[cfg(unix)]
        UnidentifiedKind::Unreadable,
    ];

    for kind in cases {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let missing = root.join("proj-a/missing.jsonl");
        let peer = root.join("proj-b/peer.jsonl");
        write_jsonl(
            &missing,
            &[pi_header("pi-missing"), pi_message("m1", "missing old")],
        );
        write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer old")]);
        let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
        let base = refresh(&index, &registry, false)
            .unwrap()
            .commit
            .generation_id;

        // Stage deletion of `missing` while updating `peer`.
        fs::remove_file(&missing).unwrap();
        append_jsonl(&peer, &pi_message("p2", "peer new"));
        let added = root.join("proj-c/reappearing.jsonl");
        let added_clone = added.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            fs::create_dir_all(added_clone.parent().unwrap()).unwrap();
            match kind {
                UnidentifiedKind::Empty => fs::write(&added_clone, b"").unwrap(),
                UnidentifiedKind::IncompleteHeader => {
                    fs::write(&added_clone, br#"{"type":"session","id":"pi-"#).unwrap()
                }
                #[cfg(unix)]
                UnidentifiedKind::Unreadable => {
                    use std::os::unix::fs::PermissionsExt;
                    write_jsonl(
                        &added_clone,
                        &[pi_header("pi-missing"), pi_message("m2", "resurrected")],
                    );
                    fs::set_permissions(&added_clone, fs::Permissions::from_mode(0o000)).unwrap();
                }
            }
        });

        let result = refresh(&index, &registry, false);
        #[cfg(unix)]
        if matches!(kind, UnidentifiedKind::Unreadable) && added.exists() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&added, fs::Permissions::from_mode(0o600));
        }
        assert!(
            fired.load(Ordering::SeqCst),
            "kind={kind:?}: hook did not fire"
        );
        // Skip root-user Unix environments where chmod 000 remains readable.
        #[cfg(unix)]
        if matches!(kind, UnidentifiedKind::Unreadable) && result.is_ok() {
            let check = fs::OpenOptions::new().read(true).open(&added);
            if check.is_ok() {
                continue;
            }
        }
        assert_safe_source_changed_failure(
            result,
            &index,
            Some(&base),
            &format!("Pi staged deletion with unidentified new file {kind:?}"),
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-missing"),
            vec!["missing old"]
        );
    }

    // Without staged deletions, a newly appearing 0-byte `.jsonl` must not block peers.
    let temp = crate::test_support_paths::tempdir().unwrap();
    let root = temp.path().join("sessions");
    let index = temp.path().join("index");
    let peer = root.join("proj-b/peer.jsonl");
    write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer 1")]);
    let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
    refresh(&index, &registry, false).unwrap();

    append_jsonl(&peer, &pi_message("p2", "peer 2"));
    let added = root.join("proj-c/brand-new-empty.jsonl");
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
        fired_clone.store(true, Ordering::SeqCst);
        fs::create_dir_all(added.parent().unwrap()).unwrap();
        fs::write(&added, b"").unwrap();
    });
    let receipt = refresh(&index, &registry, false).unwrap();
    assert!(fired.load(Ordering::SeqCst));
    assert!(receipt.failed_routes.is_empty(), "{receipt:?}");
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Pi, "pi-peer"),
        vec!["peer 1", "peer 2"]
    );
}

/// Finding #4b: in Codex, a mid-capture conflicting alias (e.g. a higher-priority
/// `.jsonl` appearing for an already-claimed `.jsonl.zst` session) and a newly
/// appearing unreadable mid-write `.jsonl.zst` while deletions are staged must
/// both fail closed with `SourceChanged`.
#[test]
fn codex_mid_capture_alias_and_staged_deletion_unreadable_zst_fail_closed() {
    // Part 1: mid-capture higher-priority `.jsonl` alias for an admitted `.jsonl.zst`.
    {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let id = "019fb000-0000-7000-8000-000000004001";
        let peer_id = "019fb000-0000-7000-8000-000000004002";
        let zst_path = root.join(format!(
            "2026/08/18/rollout-2026-08-18T01-00-00-{id}.jsonl.zst"
        ));
        let peer_path = root.join(format!(
            "2026/08/18/rollout-2026-08-18T01-00-00-{peer_id}.jsonl"
        ));
        write_zstd_jsonl(&zst_path, &[codex_session_meta(id), codex_message("zst 1")]);
        write_jsonl(
            &peer_path,
            &[codex_session_meta(peer_id), codex_message("peer 1")],
        );
        let registry = registry_for(CaptureProvider::Codex, CODEX_TREE_SOURCE_FORMAT, &root);
        let base = refresh(&index, &registry, true)
            .unwrap()
            .commit
            .generation_id;

        append_jsonl(&peer_path, &codex_message("peer 2"));
        let alias_jsonl = root.join(format!("2026/08/18/rollout-2026-08-18T01-00-00-{id}.jsonl"));
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            write_jsonl(
                &alias_jsonl,
                &[
                    codex_session_meta(id),
                    codex_message("higher priority jsonl"),
                ],
            );
        });

        let result = refresh(&index, &registry, true);
        assert!(fired.load(Ordering::SeqCst), "hook did not fire");
        assert_safe_source_changed_failure(
            result,
            &index,
            Some(&base),
            "Codex mid-capture .jsonl alias for admitted .jsonl.zst",
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Codex, id),
            vec!["zst 1"]
        );
    }

    // Part 2: staged deletion + newly appearing truncated `.jsonl.zst` (no UUID
    // in filename) fails closed instead of falsely deleting the missing session.
    {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let missing_id = "019fb000-0000-7000-8000-000000004003";
        let peer_id = "019fb000-0000-7000-8000-000000004004";
        let missing = root.join(format!(
            "2026/08/18/rollout-2026-08-18T01-00-00-{missing_id}.jsonl"
        ));
        let peer = root.join(format!(
            "2026/08/18/rollout-2026-08-18T01-00-00-{peer_id}.jsonl"
        ));
        write_jsonl(
            &missing,
            &[codex_session_meta(missing_id), codex_message("missing old")],
        );
        write_jsonl(
            &peer,
            &[codex_session_meta(peer_id), codex_message("peer old")],
        );
        let registry = registry_for(CaptureProvider::Codex, CODEX_TREE_SOURCE_FORMAT, &root);
        let base = refresh(&index, &registry, true)
            .unwrap()
            .commit
            .generation_id;

        fs::remove_file(&missing).unwrap();
        append_jsonl(&peer, &codex_message("peer new"));
        let truncated_zst = root.join("2026/08/19/in-progress-rollout.jsonl.zst");
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            fs::create_dir_all(truncated_zst.parent().unwrap()).unwrap();
            // Partial / truncated zstd magic header (unreadable mid-write).
            fs::write(&truncated_zst, [0x28, 0xb5, 0x2f, 0xfd, 0x00]).unwrap();
        });

        let result = refresh(&index, &registry, true);
        assert!(fired.load(Ordering::SeqCst), "hook did not fire");
        assert_safe_source_changed_failure(
            result,
            &index,
            Some(&base),
            "Codex staged deletion with mid-write truncated .jsonl.zst",
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Codex, missing_id),
            vec!["missing old"]
        );
    }
}

/// Finding #5: unlinking a relative-routed leaf mid-capture must surface as
/// retryable `SourceChanged`, never non-retryable `InvalidSource`.
#[test]
fn relative_leaf_unlink_mid_capture_reports_retryable_source_changed() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let root = temp.path().join("sessions");
    let index = temp.path().join("index");
    let doomed = root.join("proj-a/doomed.jsonl");
    let peer = root.join("proj-b/peer.jsonl");
    write_jsonl(
        &doomed,
        &[pi_header("pi-doomed"), pi_message("d1", "doomed 1")],
    );
    write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer 1")]);
    let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
    let base = refresh(&index, &registry, false)
        .unwrap()
        .commit
        .generation_id;

    append_jsonl(&doomed, &pi_message("d2", "doomed 2"));
    append_jsonl(&peer, &pi_message("p2", "peer 2"));
    let doomed_clone = doomed.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
        fired_clone.store(true, Ordering::SeqCst);
        fs::remove_file(&doomed_clone).unwrap();
    });

    let result = refresh(&index, &registry, false);
    assert!(fired.load(Ordering::SeqCst), "hook did not fire");
    assert_safe_source_changed_failure(
        result,
        &index,
        Some(&base),
        "Relative leaf unlink mid-capture",
    );
}

/// Finding #6a: an OMP pending leaf (valid 256-byte `OmpTitleSlotV1` on line 1,
/// incomplete session header on line 2) must mask its title slot in the frozen
/// prefix hash so a concurrent in-place title update does not fail `SourceChanged`.
#[test]
fn omp_incomplete_header_pending_leaf_tolerates_concurrent_title_update() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let root = temp.path().join("sessions");
    let index = temp.path().join("index");
    let omp_pending = root.join("proj-a/omp-pending.jsonl");
    let peer = root.join("proj-b/peer.jsonl");
    fs::create_dir_all(omp_pending.parent().unwrap()).unwrap();
    fs::create_dir_all(peer.parent().unwrap()).unwrap();

    let full_header = serde_json::to_vec(&pi_header("omp-pending-1")).unwrap();
    let mut initial = omp_title_slot("Initial OMP title");
    initial.extend_from_slice(&full_header[..full_header.len() / 2]);
    fs::write(&omp_pending, &initial).unwrap();
    write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer 1")]);
    let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);

    let omp_clone = omp_pending.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
        fired_clone.store(true, Ordering::SeqCst);
        overwrite_omp_title(&omp_clone, "Updated OMP title mid-capture");
    });

    let receipt = refresh(&index, &registry, false).unwrap();
    assert!(fired.load(Ordering::SeqCst), "hook did not fire");
    assert!(receipt.failed_routes.is_empty(), "{receipt:?}");
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Pi, "pi-peer"),
        vec!["peer 1"]
    );
    assert!(indexed_bodies(&index, CaptureProvider::Pi, "omp-pending-1").is_empty());

    // Finish the header and message; the next refresh must pick up the OMP session.
    let mut file = OpenOptions::new().append(true).open(&omp_pending).unwrap();
    file.write_all(&full_header[full_header.len() / 2..])
        .unwrap();
    file.write_all(b"\n").unwrap();
    file.flush().unwrap();
    append_jsonl(&omp_pending, &pi_message("o1", "omp body 1"));

    let recovered = refresh(&index, &registry, false).unwrap();
    assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Pi, "omp-pending-1"),
        vec!["omp body 1"]
    );
}

/// Finding #6b: after post-probe growth updates a cached Pi leaf, subsequent
/// idle refreshes must not re-hash the prefix because `cached.identity_probe`
/// stays in sync with `leaf.observation()`.
#[test]
fn pi_post_probe_growth_syncs_cached_identity_probe_for_zero_rehash_idle_refresh() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let root = temp.path().join("sessions");
    let index = temp.path().join("index");
    let leaf = root.join("proj-a/session.jsonl");
    write_jsonl(
        &leaf,
        &[pi_header("pi-cache-sync"), pi_message("m1", "first")],
    );
    let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);

    // Grow the file during initial discovery right after the probe's
    // append-observation route-binding hook fires so `observe_frozen_after_identity_probe`
    // observes a newer post-probe length than the probe's initial observation.
    let canonical_leaf = fs::canonicalize(&leaf).unwrap();
    let leaf_clone = leaf.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    set_after_jsonl_append_observation_route_binding_hook(canonical_leaf.clone(), move || {
        fired_clone.store(true, Ordering::SeqCst);
        append_jsonl(&leaf_clone, &pi_message("m2", "post-probe growth"));
    });

    let first = refresh(&index, &registry, false).unwrap();
    assert!(fired.load(Ordering::SeqCst), "hook did not fire");
    assert!(first.failed_routes.is_empty(), "{first:?}");
    // Second refresh catches up the grown suffix and stabilizes the cache.
    let second = refresh(&index, &registry, false).unwrap();
    assert!(second.failed_routes.is_empty(), "{second:?}");

    // Now the file is completely idle; a third refresh must perform zero
    // prefix re-hashing.
    let tracked = track_jsonl_prefix_hash_bytes(canonical_leaf);
    let idle = refresh(&index, &registry, false).unwrap();
    assert!(idle.failed_routes.is_empty(), "{idle:?}");
    assert_eq!(
        tracked.bytes(),
        0,
        "idle refresh needlessly re-hashed prefix bytes after post-probe growth"
    );
}

/// Finding #7: under `FrozenOpeningAllowAdditions`, an unobserved quarantined
/// leaf (`observation: None`, e.g. `chmod 000`) must remain present through
/// terminal revalidation in both cold and warm/incremental captures.
#[cfg(unix)]
#[test]
fn unobserved_quarantined_leaf_unlink_fails_closed_in_frozen_mode() {
    use std::os::unix::fs::PermissionsExt;

    for warm in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let peer = root.join("proj-a/peer.jsonl");
        let unreadable = root.join("proj-a/unreadable.jsonl");
        write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer 1")]);
        write_jsonl(
            &unreadable,
            &[pi_header("pi-unreadable"), pi_message("u1", "secret")],
        );
        let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
        let base = if warm {
            let cold = refresh(&index, &registry, false).unwrap();
            assert!(cold.failed_routes.is_empty(), "{cold:?}");
            Some(cold.commit.generation_id)
        } else {
            None
        };

        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        if OpenOptions::new().read(true).open(&unreadable).is_ok() {
            let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600));
            return;
        }
        append_jsonl(&peer, &pi_message("p2", "peer 2"));

        let unreadable_clone = unreadable.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            fs::remove_file(&unreadable_clone).unwrap();
        });

        let result = refresh(&index, &registry, false);
        assert!(
            fired.load(Ordering::SeqCst),
            "warm={warm}: hook did not fire"
        );
        assert_safe_source_changed_failure(
            result,
            &index,
            base.as_deref(),
            &format!("Unobserved quarantined leaf unlink warm={warm}"),
        );
    }
}

/// Finding #1a (round 2): a `0`-byte non-canonical Codex rollout present at
/// opening discovery has only a provisional filename-stem source key. It must
/// still allow normal refreshes with no deletions, fail closed when deletions
/// are staged (both when it remains `0` bytes and when it receives the deleted
/// session's `session_meta` mid-capture), and fail closed when it receives an
/// active peer's `session_meta` mid-capture.
#[test]
fn codex_zero_byte_opening_rollout_fences_staged_deletion_and_mid_capture_alias() {
    // 1. Normal refresh without deletions succeeds when a 0-byte non-canonical
    // rollout is present at opening and stays 0 bytes.
    {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let peer_id = "019fa300-0000-7000-8000-000000000001";
        let peer = root.join(format!(
            "2026/08/18/rollout-2026-08-18T00-00-00-{peer_id}.jsonl"
        ));
        let zero = root.join("2026/08/18/provisional-empty.jsonl");
        write_jsonl(
            &peer,
            &[codex_session_meta(peer_id), codex_message("peer 1")],
        );
        fs::write(&zero, b"").unwrap();
        let registry = registry_for(CaptureProvider::Codex, CODEX_TREE_SOURCE_FORMAT, &root);
        let receipt = refresh(&index, &registry, true).unwrap();
        assert!(receipt.failed_routes.is_empty(), "{receipt:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Codex, peer_id),
            vec!["peer 1"]
        );
    }

    // 2. Staged deletion with a 0-byte opening non-canonical rollout must fail
    // closed both if it stays 0 bytes and if it receives the deleted session's
    // `session_meta` mid-capture.
    for write_deleted_meta in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let missing_id = "019fa300-0000-7000-8000-000000000002";
        let peer_id = "019fa300-0000-7000-8000-000000000003";
        let missing = root.join(format!(
            "2026/08/18/rollout-2026-08-18T00-00-00-{missing_id}.jsonl"
        ));
        let peer = root.join(format!(
            "2026/08/18/rollout-2026-08-18T00-01-00-{peer_id}.jsonl"
        ));
        write_jsonl(
            &missing,
            &[codex_session_meta(missing_id), codex_message("missing old")],
        );
        write_jsonl(
            &peer,
            &[codex_session_meta(peer_id), codex_message("peer old")],
        );
        let registry = registry_for(CaptureProvider::Codex, CODEX_TREE_SOURCE_FORMAT, &root);
        let base = refresh(&index, &registry, true)
            .unwrap()
            .commit
            .generation_id;

        fs::remove_file(&missing).unwrap();
        append_jsonl(&peer, &codex_message("peer new"));
        let zero = root.join("2026/08/18/provisional-empty.jsonl");
        fs::write(&zero, b"").unwrap();

        let zero_clone = zero.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            if write_deleted_meta {
                append_jsonl(&zero_clone, &codex_session_meta(missing_id));
                append_jsonl(&zero_clone, &codex_message("resurrected body"));
            }
        });

        let result = refresh(&index, &registry, true);
        assert!(
            fired.load(Ordering::SeqCst),
            "write_deleted_meta={write_deleted_meta}: hook did not fire"
        );
        assert_safe_source_changed_failure(
            result,
            &index,
            Some(&base),
            &format!("Codex 0-byte opening rollout staged deletion write_deleted_meta={write_deleted_meta}"),
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Codex, missing_id),
            vec!["missing old"]
        );
    }

    // 3. No deletions: a 0-byte opening non-canonical rollout receiving an
    // active peer's `session_meta` mid-capture must fail closed as an alias.
    {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let peer_id = "019fa300-0000-7000-8000-000000000004";
        let peer = root.join(format!(
            "2026/08/18/rollout-2026-08-18T00-00-00-{peer_id}.jsonl"
        ));
        let zero = root.join("2026/08/18/provisional-empty.jsonl");
        write_jsonl(
            &peer,
            &[codex_session_meta(peer_id), codex_message("peer old")],
        );
        fs::write(&zero, b"").unwrap();
        let registry = registry_for(CaptureProvider::Codex, CODEX_TREE_SOURCE_FORMAT, &root);
        let base = refresh(&index, &registry, true)
            .unwrap()
            .commit
            .generation_id;

        append_jsonl(&peer, &codex_message("peer new"));
        let zero_clone = zero.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            append_jsonl(&zero_clone, &codex_session_meta(peer_id));
            append_jsonl(&zero_clone, &codex_message("diverging alias body"));
        });

        let result = refresh(&index, &registry, true);
        assert!(fired.load(Ordering::SeqCst), "hook did not fire");
        assert_safe_source_changed_failure(
            result,
            &index,
            Some(&base),
            "Codex 0-byte opening rollout mid-capture alias",
        );
    }
}

/// Finding #1b (round 2): an opening `Pending` incomplete-header leaf in Codex
/// that finishes writing its header mid-capture with an already-claimed session
/// identity must fail closed in both cold and warm/partial publication.
#[test]
fn codex_opening_pending_leaf_completing_into_claimed_alias_fails_closed() {
    for warm in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let peer_id = "019fa300-0000-7000-8000-000000000005";
        let peer = root.join(format!(
            "2026/08/18/rollout-2026-08-18T00-00-00-{peer_id}.jsonl"
        ));
        write_jsonl(
            &peer,
            &[codex_session_meta(peer_id), codex_message("peer 1")],
        );
        let registry = registry_for(CaptureProvider::Codex, CODEX_TREE_SOURCE_FORMAT, &root);
        let base = if warm {
            let cold = refresh(&index, &registry, true).unwrap();
            assert!(cold.failed_routes.is_empty(), "{cold:?}");
            Some(cold.commit.generation_id)
        } else {
            None
        };

        let pending = root.join("2026/08/18/provisional-pending.jsonl");
        let full_header = serde_json::to_vec(&codex_session_meta(peer_id)).unwrap();
        let split = full_header.len() / 2;
        fs::write(&pending, &full_header[..split]).unwrap();
        if warm {
            append_jsonl(&peer, &codex_message("peer 2"));
        }

        let pending_clone = pending.clone();
        let remainder = full_header[split..].to_vec();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            let mut file = OpenOptions::new()
                .append(true)
                .open(&pending_clone)
                .unwrap();
            file.write_all(&remainder).unwrap();
            file.write_all(b"\n").unwrap();
            file.flush().unwrap();
            append_jsonl(&pending_clone, &codex_message("diverging pending alias"));
        });

        let result = refresh(&index, &registry, true);
        assert!(
            fired.load(Ordering::SeqCst),
            "warm={warm}: hook did not fire"
        );
        assert_safe_source_changed_failure(
            result,
            &index,
            base.as_deref(),
            &format!("Codex opening Pending leaf completing into alias warm={warm}"),
        );
    }
}

/// Finding #1b (round 2): an opening `Pending` incomplete-header leaf in Pi
/// that finishes writing its header mid-capture with an already-claimed session
/// identity must fail closed in both cold and warm/partial publication.
#[test]
fn pi_opening_pending_leaf_completing_into_claimed_alias_fails_closed() {
    for warm in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let peer_id = "pi-claimed-peer";
        let peer = root.join("proj-a/peer.jsonl");
        write_jsonl(&peer, &[pi_header(peer_id), pi_message("p1", "peer 1")]);
        let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
        let base = if warm {
            let cold = refresh(&index, &registry, false).unwrap();
            assert!(cold.failed_routes.is_empty(), "{cold:?}");
            Some(cold.commit.generation_id)
        } else {
            None
        };

        let pending = root.join("proj-a/pending-alias.jsonl");
        let full_header = serde_json::to_vec(&pi_header(peer_id)).unwrap();
        let split = full_header.len() / 2;
        fs::write(&pending, &full_header[..split]).unwrap();
        if warm {
            append_jsonl(&peer, &pi_message("p2", "peer 2"));
        }

        let pending_clone = pending.clone();
        let remainder = full_header[split..].to_vec();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            let mut file = OpenOptions::new()
                .append(true)
                .open(&pending_clone)
                .unwrap();
            file.write_all(&remainder).unwrap();
            file.write_all(b"\n").unwrap();
            file.flush().unwrap();
            append_jsonl(&pending_clone, &pi_message("a1", "diverging pending alias"));
        });

        let result = refresh(&index, &registry, false);
        assert!(
            fired.load(Ordering::SeqCst),
            "warm={warm}: hook did not fire"
        );
        assert_safe_source_changed_failure(
            result,
            &index,
            base.as_deref(),
            &format!("Pi opening Pending leaf completing into alias warm={warm}"),
        );
    }
}

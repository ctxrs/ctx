//! Known-answer isolation tests for live JSONL appends and concurrent session
//! additions across Pi, OMP (mutable title slot), Codex (sessions + prompt
//! history), and Claude (full-directory incremental).

use std::{
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use ctx_history_core::CaptureProvider;
use ctx_history_index::{VerifiedIndex, WriterOptions};
use ctx_history_provider_runtime::{
    set_after_jsonl_append_observation_route_binding_hook, set_after_jsonl_semantic_preflight_hook,
    set_before_jsonl_terminal_physical_revalidation_hook,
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
const CODEX_SESSION_SOURCE_FORMAT: &str = "codex_session_jsonl_tree";
const CODEX_HISTORY_SOURCE_FORMAT: &str = "codex_history_jsonl";
const OMP_TITLE_SLOT_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RaceAt {
    Discovery,
    Preflight,
    Terminal,
}

fn writer_options() -> WriterOptions {
    WriterOptions {
        indexer_threads: 1,
        memory_bytes: 15_000_000,
    }
}

fn registry_for(
    provider: CaptureProvider,
    source_format: &'static str,
    root: &Path,
) -> SourceBackedProviderRegistry {
    let mut registry = SourceBackedProviderRegistry::new();
    register_landed_source_backed_route(
        &mut registry,
        fixture_provider_source_at(provider, source_format, ProviderImportSupport::Native, root),
        SourceBackedRouteSelection::Automatic,
    )
    .unwrap();
    assert_eq!(registry.routes().len(), 1);
    registry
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
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();
}

fn append_jsonl(path: &Path, row: &Value) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    serde_json::to_writer(&mut file, row).unwrap();
    file.write_all(b"\n").unwrap();
    file.sync_all().unwrap();
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

fn indexed_bodies(index: &Path, provider: CaptureProvider, session_id: &str) -> Vec<String> {
    let verified = VerifiedIndex::open_pinned(index).unwrap();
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
        "timestamp": "2026-12-01T00:00:00Z",
        "cwd": "/tmp/pi-live-isolation",
    })
}

fn pi_message(entry_id: &str, body: &str) -> Value {
    json!({
        "type": "message",
        "id": entry_id,
        "timestamp": "2026-12-01T00:00:01Z",
        "message": {"role": "user", "content": body},
    })
}

fn omp_title_slot(title: &str) -> Vec<u8> {
    let mut value = json!({
        "type": "title",
        "v": 1,
        "title": title,
        "source": "auto",
        "updatedAt": "2026-12-01T00:00:00.000Z",
        "pad": "",
    });
    let padding = OMP_TITLE_SLOT_BYTES - 1 - serde_json::to_vec(&value).unwrap().len();
    value["pad"] = json!(" ".repeat(padding));
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    assert_eq!(bytes.len(), OMP_TITLE_SLOT_BYTES);
    bytes
}

fn write_omp_session(path: &Path, title: &str, session_id: &str, entry_id: &str, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = omp_title_slot(title);
    serde_json::to_writer(&mut bytes, &pi_header(session_id)).unwrap();
    bytes.push(b'\n');
    serde_json::to_writer(&mut bytes, &pi_message(entry_id, body)).unwrap();
    bytes.push(b'\n');
    fs::write(path, bytes).unwrap();
}

fn overwrite_omp_title(path: &Path, title: &str) {
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&omp_title_slot(title)).unwrap();
    file.sync_all().unwrap();
}

fn codex_session_meta(session_id: &str) -> Value {
    json!({
        "timestamp": "2026-12-01T00:00:00Z",
        "type": "session_meta",
        "payload": {
            "id": session_id,
            "session_id": session_id,
            "timestamp": "2026-12-01T00:00:00Z",
            "cwd": "/tmp/codex-live-isolation",
            "originator": "codex_cli_rs",
            "cli_version": "0.1.0",
            "source": "cli",
            "model_provider": "openai",
        }
    })
}

fn codex_message(body: &str) -> Value {
    json!({
        "timestamp": "2026-12-01T00:00:01Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": body}],
        }
    })
}

fn codex_prompt_row(session_id: &str, ts: i64, text: &str) -> Value {
    json!({
        "session_id": session_id,
        "ts": ts,
        "text": text,
    })
}

fn claude_message(session_id: &str, uuid: &str, body: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "sessionId": session_id,
        "timestamp": "2026-12-01T00:00:01Z",
        "message": {"role": "user", "content": body},
    })
}

fn inject_race(
    at: RaceAt,
    root: &Path,
    leaf: &Path,
    change: impl FnOnce() + Send + 'static,
) -> Arc<AtomicBool> {
    let fired = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&fired);
    let wrapped = move || {
        change();
        observed.store(true, Ordering::SeqCst);
    };
    match at {
        RaceAt::Discovery => {
            set_after_jsonl_append_observation_route_binding_hook(leaf.to_path_buf(), wrapped)
        }
        RaceAt::Preflight => set_after_jsonl_semantic_preflight_hook(leaf.to_path_buf(), wrapped),
        RaceAt::Terminal => {
            set_before_jsonl_terminal_physical_revalidation_hook(root.to_path_buf(), wrapped)
        }
    }
    fired
}

fn assert_safe_source_changed_failure(
    result: SourceBackedCoordinatorResult<SourceBackedRefreshReceipt>,
    index: &Path,
    base_generation: Option<&str>,
    context: &str,
) {
    match result {
        Ok(receipt) => {
            assert!(
                base_generation.is_some(),
                "{context}: cold failure published: {receipt:?}"
            );
            assert!(
                receipt.successful_route_ids.is_empty(),
                "{context}: {receipt:?}"
            );
            assert!(
                matches!(receipt.failed_routes.as_slice(), [failure]
                    if failure.class == SourceBackedSourceFailureClass::SourceChanged
                        && failure.carried_forward),
                "{context}: {receipt:?}"
            );
        }
        Err(SourceBackedCoordinatorError::NoUsableSourceRoutes { failed_routes }) => {
            assert!(base_generation.is_none(), "{context}: {failed_routes:?}");
            assert!(
                matches!(failed_routes.failures(), [failure]
                    if failure.class == SourceBackedSourceFailureClass::SourceChanged),
                "{context}: {failed_routes:?}"
            );
        }
        Err(SourceBackedCoordinatorError::Index(
            ctx_history_index::IndexError::SourceInvalidated(_),
        )) => {}
        other => panic!("{context}: unexpected failure: {other:?}"),
    }
    match base_generation {
        Some(expected) => assert_eq!(
            VerifiedIndex::open_pinned(index).unwrap().generation_id(),
            expected,
            "{context}"
        ),
        None => assert!(VerifiedIndex::open_pinned(index).is_err(), "{context}"),
    }
}

#[test]
fn pi_live_append_and_new_session_during_capture_publish_peers_and_frozen_prefix() {
    for warm in [false, true] {
        for incremental in [false, true] {
            if incremental && !warm {
                continue;
            }
            for at in [RaceAt::Discovery, RaceAt::Terminal] {
                let temp = crate::test_support_paths::tempdir().unwrap();
                let root = temp.path().join("sessions");
                let index = temp.path().join("index");
                let racing = root.join("proj-a/racing.jsonl");
                let peer_a = root.join("proj-a/peer-a.jsonl");
                let peer_b = root.join("proj-b/peer-b.jsonl");
                let added = root.join("proj-b/added.jsonl");
                write_jsonl(
                    &racing,
                    &[pi_header("pi-racing"), pi_message("r1", "racing first")],
                );
                write_jsonl(
                    &peer_a,
                    &[pi_header("pi-peer-a"), pi_message("a1", "peer-a first")],
                );
                write_jsonl(
                    &peer_b,
                    &[pi_header("pi-peer-b"), pi_message("b1", "peer-b first")],
                );
                let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
                if warm {
                    refresh(&index, &registry, false).unwrap();
                }

                append_jsonl(&racing, &pi_message("r2", "racing second"));
                append_jsonl(&peer_a, &pi_message("a2", "peer-a second"));
                append_jsonl(&peer_b, &pi_message("b2", "peer-b second"));

                let hook_leaf = fs::canonicalize(&racing).unwrap();
                let racing_clone = hook_leaf.clone();
                let added_clone = added.clone();
                let fired = inject_race(at, &root, &hook_leaf, move || {
                    append_jsonl(&racing_clone, &pi_message("r3", "racing third"));
                    write_jsonl(
                        &added_clone,
                        &[pi_header("pi-added"), pi_message("n1", "added first")],
                    );
                });

                let receipt = refresh(&index, &registry, incremental).unwrap_or_else(|error| {
                    panic!("Pi warm={warm}, incremental={incremental}, at={at:?}: {error:?}")
                });
                assert!(
                    fired.load(Ordering::SeqCst),
                    "Pi hook did not fire: warm={warm}, incremental={incremental}, at={at:?}"
                );
                assert!(
                    receipt.failed_routes.is_empty(),
                    "Pi warm={warm}, incremental={incremental}, at={at:?}: {receipt:?}"
                );
                assert!(receipt.logical_source_failures.is_empty(), "{receipt:?}");
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Pi, "pi-peer-a"),
                    vec!["peer-a first", "peer-a second"]
                );
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Pi, "pi-peer-b"),
                    vec!["peer-b first", "peer-b second"]
                );
                let expected_racing = if at == RaceAt::Discovery {
                    vec!["racing first", "racing second", "racing third"]
                } else {
                    vec!["racing first", "racing second"]
                };
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Pi, "pi-racing"),
                    expected_racing
                );
                if at == RaceAt::Terminal {
                    assert!(indexed_bodies(&index, CaptureProvider::Pi, "pi-added").is_empty());
                }

                let recovered = refresh(&index, &registry, incremental).unwrap();
                assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Pi, "pi-racing"),
                    vec!["racing first", "racing second", "racing third"]
                );
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Pi, "pi-added"),
                    vec!["added first"]
                );
            }
        }
    }
}

#[test]
fn pi_omp_live_append_and_title_update_during_capture_publish_peers_and_frozen_prefix() {
    for warm in [false, true] {
        for at in [RaceAt::Discovery, RaceAt::Terminal] {
            let temp = crate::test_support_paths::tempdir().unwrap();
            let root = temp.path().join("sessions");
            let index = temp.path().join("index");
            let racing = root.join("proj-a/omp-racing.jsonl");
            let peer = root.join("proj-a/omp-peer.jsonl");
            let added = root.join("proj-b/omp-added.jsonl");
            write_omp_session(&racing, "initial", "omp-racing", "r1", "omp racing first");
            write_omp_session(&peer, "peer initial", "omp-peer", "p1", "omp peer first");
            let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
            if warm {
                refresh(&index, &registry, false).unwrap();
            }

            append_jsonl(&racing, &pi_message("r2", "omp racing second"));
            append_jsonl(&peer, &pi_message("p2", "omp peer second"));
            let hook_leaf = fs::canonicalize(&racing).unwrap();
            let racing_clone = hook_leaf.clone();
            let added_clone = added.clone();
            let fired = inject_race(at, &root, &hook_leaf, move || {
                overwrite_omp_title(&racing_clone, "live title update");
                append_jsonl(&racing_clone, &pi_message("r3", "omp racing third"));
                write_omp_session(&added_clone, "new", "omp-added", "n1", "omp added first");
            });

            let receipt = refresh(&index, &registry, false)
                .unwrap_or_else(|error| panic!("OMP warm={warm}, at={at:?}: {error:?}"));
            assert!(
                fired.load(Ordering::SeqCst),
                "OMP hook did not fire: warm={warm}, at={at:?}"
            );
            assert!(
                receipt.failed_routes.is_empty(),
                "OMP warm={warm}, at={at:?}: {receipt:?}"
            );
            assert!(receipt.logical_source_failures.is_empty(), "{receipt:?}");
            assert_eq!(
                indexed_bodies(&index, CaptureProvider::Pi, "omp-peer"),
                vec!["omp peer first", "omp peer second"]
            );
            let expected_racing = if at == RaceAt::Discovery {
                vec!["omp racing first", "omp racing second", "omp racing third"]
            } else {
                vec!["omp racing first", "omp racing second"]
            };
            assert_eq!(
                indexed_bodies(&index, CaptureProvider::Pi, "omp-racing"),
                expected_racing
            );

            let recovered = refresh(&index, &registry, false).unwrap();
            assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
            assert_eq!(
                indexed_bodies(&index, CaptureProvider::Pi, "omp-racing"),
                vec!["omp racing first", "omp racing second", "omp racing third"]
            );
            assert_eq!(
                indexed_bodies(&index, CaptureProvider::Pi, "omp-added"),
                vec!["omp added first"]
            );
        }
    }
}

#[test]
fn pi_incomplete_header_completing_mid_capture_does_not_block_peers() {
    for warm in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let pending = root.join("pending.jsonl");
        let peer = root.join("peer.jsonl");
        let full_header = serde_json::to_vec(&pi_header("pi-pending")).unwrap();
        write_jsonl(
            &pending,
            &[pi_header("pi-pending"), pi_message("p1", "pending old")],
        );
        write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("a1", "peer old")]);
        let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
        if warm {
            refresh(&index, &registry, false).unwrap();
        }

        // Write an unfinished session header (no newline yet) and update peer.
        fs::write(&pending, &full_header[..full_header.len() / 2]).unwrap();
        append_jsonl(&peer, &pi_message("a2", "peer new"));
        let pending_clone = pending.clone();
        let remainder = full_header[full_header.len() / 2..].to_vec();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            append_bytes(&pending_clone, &remainder);
            append_bytes(&pending_clone, b"\n");
            append_jsonl(&pending_clone, &pi_message("p2", "pending new"));
        });

        let receipt = refresh(&index, &registry, false).unwrap();
        assert!(
            fired.load(Ordering::SeqCst),
            "warm={warm}: hook did not fire"
        );
        assert!(receipt.failed_routes.is_empty(), "warm={warm}: {receipt:?}");
        assert!(receipt.removals.is_empty());
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-peer"),
            vec!["peer old", "peer new"]
        );
        let expected_pending: Vec<&str> = if warm { vec!["pending old"] } else { vec![] };
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-pending"),
            expected_pending
        );

        let recovered = refresh(&index, &registry, false).unwrap();
        assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-pending"),
            vec!["pending new"]
        );
    }
}

#[test]
fn pi_destructive_rewrite_truncation_and_replacement_still_fail_closed() {
    #[derive(Clone, Copy, Debug)]
    enum Corruption {
        SameLength,
        RewriteAndAppend,
        Truncate,
        Replace,
    }

    for warm in [false, true] {
        for corruption in [
            Corruption::SameLength,
            Corruption::RewriteAndAppend,
            Corruption::Truncate,
            Corruption::Replace,
        ] {
            let temp = crate::test_support_paths::tempdir().unwrap();
            let root = temp.path().join("sessions");
            let index = temp.path().join("index");
            let racing = root.join("racing.jsonl");
            let peer = root.join("peer.jsonl");
            write_jsonl(
                &racing,
                &[pi_header("pi-racing"), pi_message("r1", "alpha")],
            );
            write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer old")]);
            let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
            let base = warm.then(|| {
                refresh(&index, &registry, false)
                    .unwrap()
                    .commit
                    .generation_id
            });

            append_jsonl(&racing, &pi_message("r2", "second"));
            append_jsonl(&peer, &pi_message("p2", "peer new"));
            let changed = racing.clone();
            let fired = Arc::new(AtomicBool::new(false));
            let fired_clone = Arc::clone(&fired);
            set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
                fired_clone.store(true, Ordering::SeqCst);
                let bytes = fs::read(&changed).unwrap();
                match corruption {
                    Corruption::SameLength | Corruption::RewriteAndAppend => {
                        let modified = fs::metadata(&changed).unwrap().modified().unwrap();
                        let rewritten = String::from_utf8(bytes).unwrap().replace("alpha", "omega");
                        fs::write(&changed, rewritten).unwrap();
                        if matches!(corruption, Corruption::SameLength) {
                            OpenOptions::new()
                                .write(true)
                                .open(&changed)
                                .unwrap()
                                .set_modified(modified)
                                .unwrap();
                        } else {
                            append_jsonl(&changed, &pi_message("r3", "third"));
                        }
                    }
                    Corruption::Truncate => fs::write(&changed, b"").unwrap(),
                    Corruption::Replace => {
                        let replacement = changed.with_extension("replacement");
                        fs::write(&replacement, bytes).unwrap();
                        fs::rename(replacement, &changed).unwrap();
                    }
                }
            });

            let result = refresh(&index, &registry, false);
            assert!(
                fired.load(Ordering::SeqCst),
                "Pi warm={warm}, corruption={corruption:?}: hook did not fire"
            );
            assert_safe_source_changed_failure(
                result,
                &index,
                base.as_deref(),
                &format!("Pi warm={warm}, corruption={corruption:?}"),
            );
            if warm {
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Pi, "pi-peer"),
                    vec!["peer old"]
                );
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Pi, "pi-racing"),
                    vec!["alpha"]
                );
            }
        }
    }
}

#[test]
fn codex_live_append_and_new_session_in_dated_subdirs_publish_peers_and_frozen_prefix() {
    let racing_id = "019fb000-0000-7000-8000-000000001228";
    let peer_a_id = "019fb000-0000-7000-8000-000000001229";
    let peer_b_id = "019fb000-0000-7000-8000-00000000122a";
    let added_id = "019fb000-0000-7000-8000-00000000122b";

    for warm in [false, true] {
        for incremental in [false, true] {
            if incremental && !warm {
                continue;
            }
            for at in [RaceAt::Discovery, RaceAt::Terminal] {
                let temp = crate::test_support_paths::tempdir().unwrap();
                let root = temp.path().join("sessions");
                let index = temp.path().join("index");
                let racing = root.join(format!("2026/12/01/rollout-{racing_id}.jsonl"));
                let peer_a = root.join(format!("2026/12/01/rollout-{peer_a_id}.jsonl"));
                let peer_b = root.join(format!("2026/12/02/rollout-{peer_b_id}.jsonl"));
                let added = root.join(format!("2026/12/02/rollout-{added_id}.jsonl"));

                write_jsonl(
                    &racing,
                    &[
                        codex_session_meta(racing_id),
                        codex_message("codex racing first"),
                    ],
                );
                write_jsonl(
                    &peer_a,
                    &[
                        codex_session_meta(peer_a_id),
                        codex_message("codex peer-a first"),
                    ],
                );
                write_jsonl(
                    &peer_b,
                    &[
                        codex_session_meta(peer_b_id),
                        codex_message("codex peer-b first"),
                    ],
                );
                let registry =
                    registry_for(CaptureProvider::Codex, CODEX_SESSION_SOURCE_FORMAT, &root);
                if warm {
                    refresh(&index, &registry, false).unwrap();
                }

                append_jsonl(&racing, &codex_message("codex racing second"));
                append_jsonl(&peer_a, &codex_message("codex peer-a second"));
                append_jsonl(&peer_b, &codex_message("codex peer-b second"));

                let racing_clone = racing.clone();
                let added_clone = added.clone();
                let fired = Arc::new(AtomicBool::new(false));
                let fired_clone = Arc::clone(&fired);
                let hook = move || {
                    fired_clone.store(true, Ordering::SeqCst);
                    append_jsonl(&racing_clone, &codex_message("codex racing third"));
                    write_jsonl(
                        &added_clone,
                        &[
                            codex_session_meta(added_id),
                            codex_message("codex added first"),
                        ],
                    );
                };
                if at == RaceAt::Discovery {
                    ctx_history_provider_codex::codex::nativepath::source_backed::install_after_codex_metadata_inventory_hook(root.clone(), hook);
                } else {
                    set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), hook);
                }

                let receipt = refresh(&index, &registry, incremental).unwrap_or_else(|error| {
                    panic!("Codex warm={warm}, incremental={incremental}, at={at:?}: {error:?}")
                });
                assert!(
                    fired.load(Ordering::SeqCst),
                    "Codex warm={warm}, incremental={incremental}, at={at:?}: hook did not fire"
                );
                assert!(
                    receipt.failed_routes.is_empty(),
                    "Codex warm={warm}, incremental={incremental}, at={at:?}: {receipt:?}"
                );
                assert!(receipt.logical_source_failures.is_empty(), "{receipt:?}");
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Codex, peer_a_id),
                    vec!["codex peer-a first", "codex peer-a second"]
                );
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Codex, peer_b_id),
                    vec!["codex peer-b first", "codex peer-b second"]
                );
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Codex, racing_id),
                    vec!["codex racing first", "codex racing second"]
                );
                assert!(indexed_bodies(&index, CaptureProvider::Codex, added_id).is_empty());

                let recovered = refresh(&index, &registry, incremental).unwrap();
                assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Codex, racing_id),
                    vec![
                        "codex racing first",
                        "codex racing second",
                        "codex racing third"
                    ]
                );
                assert_eq!(
                    indexed_bodies(&index, CaptureProvider::Codex, added_id),
                    vec!["codex added first"]
                );
            }
        }
    }
}

#[test]
fn codex_discovery_walk_live_append_and_new_subdir_session_publish_peers() {
    let racing_id = "019fb000-0000-7000-8000-000000001230";
    let peer_id = "019fb000-0000-7000-8000-000000001231";
    let added_id = "019fb000-0000-7000-8000-000000001232";

    let temp = crate::test_support_paths::tempdir().unwrap();
    let root = temp.path().join("sessions");
    let index = temp.path().join("index");
    let racing = root.join(format!("2026/12/01/rollout-{racing_id}.jsonl"));
    let peer = root.join(format!("2026/12/02/rollout-{peer_id}.jsonl"));
    let added = root.join(format!("2026/12/01/rollout-{added_id}.jsonl"));

    write_jsonl(
        &racing,
        &[
            codex_session_meta(racing_id),
            codex_message("walk racing 1"),
        ],
    );
    write_jsonl(
        &peer,
        &[codex_session_meta(peer_id), codex_message("walk peer 1")],
    );
    let registry = registry_for(CaptureProvider::Codex, CODEX_SESSION_SOURCE_FORMAT, &root);

    let hook_leaf = fs::canonicalize(&racing).unwrap();
    let racing_clone = hook_leaf.clone();
    let added_clone = added.clone();
    let fired = inject_race(RaceAt::Discovery, &root, &hook_leaf, move || {
        append_jsonl(&racing_clone, &codex_message("walk racing 2"));
        write_jsonl(
            &added_clone,
            &[codex_session_meta(added_id), codex_message("walk added 1")],
        );
    });

    let receipt = refresh(&index, &registry, false)
        .unwrap_or_else(|error| panic!("Codex discovery-walk race failed: {error:?}"));
    assert!(fired.load(Ordering::SeqCst), "Codex walk hook did not fire");
    assert!(receipt.failed_routes.is_empty(), "{receipt:?}");
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Codex, peer_id),
        vec!["walk peer 1"]
    );
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Codex, racing_id),
        vec!["walk racing 1"]
    );

    let recovered = refresh(&index, &registry, false).unwrap();
    assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Codex, racing_id),
        vec!["walk racing 1", "walk racing 2"]
    );
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Codex, added_id),
        vec!["walk added 1"]
    );
}

#[test]
fn codex_prompt_history_live_append_publishes_frozen_prefix() {
    for warm in [false, true] {
        for at in [RaceAt::Discovery, RaceAt::Terminal] {
            let temp = crate::test_support_paths::tempdir().unwrap();
            let codex_dir = temp.path().join("codex");
            let history = codex_dir.join("history.jsonl");
            let sibling = codex_dir.join("sibling.tmp");
            let index = temp.path().join("index");

            write_jsonl(
                &history,
                &[codex_prompt_row(
                    "prompt-session",
                    1_787_097_600,
                    "prompt first",
                )],
            );
            let registry = registry_for(
                CaptureProvider::Codex,
                CODEX_HISTORY_SOURCE_FORMAT,
                &history,
            );
            if warm {
                refresh(&index, &registry, false).unwrap();
            }

            append_jsonl(
                &history,
                &codex_prompt_row("prompt-session", 1_787_097_601, "prompt second"),
            );
            let hook_leaf = fs::canonicalize(&history).unwrap();
            let history_clone = hook_leaf.clone();
            let fired = inject_race(at, &history, &hook_leaf, move || {
                append_jsonl(
                    &history_clone,
                    &codex_prompt_row("prompt-session", 1_787_097_602, "prompt third"),
                );
                fs::write(&sibling, b"parent dir mtime bump").unwrap();
            });

            let receipt = refresh(&index, &registry, false)
                .unwrap_or_else(|error| panic!("Codex history warm={warm}, at={at:?}: {error:?}"));
            assert!(
                fired.load(Ordering::SeqCst),
                "Codex history hook did not fire: warm={warm}, at={at:?}"
            );
            assert!(
                receipt.failed_routes.is_empty(),
                "Codex history warm={warm}, at={at:?}: {receipt:?}"
            );
            let expected = if at == RaceAt::Discovery {
                vec!["prompt first", "prompt second", "prompt third"]
            } else {
                vec!["prompt first", "prompt second"]
            };
            assert_eq!(
                indexed_bodies(&index, CaptureProvider::Codex, "prompt-session"),
                expected
            );

            let recovered = refresh(&index, &registry, false).unwrap();
            assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
            assert_eq!(
                indexed_bodies(&index, CaptureProvider::Codex, "prompt-session"),
                vec!["prompt first", "prompt second", "prompt third"]
            );
        }
    }
}

#[test]
fn claude_full_directory_incremental_live_append_publishes_peers_and_frozen_prefix() {
    for at in [RaceAt::Discovery, RaceAt::Preflight, RaceAt::Terminal] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("projects");
        let index = temp.path().join("index");
        let racing_changed = root.join("proj-a/racing-changed.jsonl");
        let racing_unchanged = root.join("proj-a/racing-unchanged.jsonl");
        let peer_changed = root.join("proj-b/peer-changed.jsonl");
        let peer_unchanged = root.join("proj-b/peer-unchanged.jsonl");
        let added = root.join("proj-c/added.jsonl");

        for (path, session, text) in [
            (&racing_changed, "racing-changed", "rc first"),
            (&racing_unchanged, "racing-unchanged", "ru first"),
            (&peer_changed, "peer-changed", "pc first"),
            (&peer_unchanged, "peer-unchanged", "pu first"),
        ] {
            write_jsonl(path, &[claude_message(session, "u1", text)]);
        }

        let registry = registry_for(CaptureProvider::Claude, CLAUDE_SOURCE_FORMAT, &root);
        refresh(&index, &registry, false).unwrap();

        // Only racing_changed and peer_changed advance before the incremental scan;
        // racing_unchanged stays unchanged at discovery and receives a live append mid-capture.
        append_jsonl(
            &racing_changed,
            &claude_message("racing-changed", "u2", "rc second"),
        );
        append_jsonl(
            &peer_changed,
            &claude_message("peer-changed", "u2", "pc second"),
        );

        let hook_leaf: PathBuf = fs::canonicalize(&racing_changed).unwrap();
        let rc_clone = hook_leaf.clone();
        let ru_clone = fs::canonicalize(&racing_unchanged).unwrap();
        let added_clone = added.clone();
        let fired = inject_race(at, &root, &hook_leaf, move || {
            append_jsonl(
                &rc_clone,
                &claude_message("racing-changed", "u3", "rc third"),
            );
            append_jsonl(
                &ru_clone,
                &claude_message("racing-unchanged", "u2", "ru second"),
            );
            write_jsonl(
                &added_clone,
                &[claude_message("added", "u1", "added first")],
            );
        });

        let receipt = refresh(&index, &registry, true)
            .unwrap_or_else(|error| panic!("Claude incremental at={at:?}: {error:?}"));
        assert!(
            fired.load(Ordering::SeqCst),
            "Claude hook did not fire: at={at:?}"
        );
        assert!(
            receipt.failed_routes.is_empty(),
            "Claude incremental at={at:?}: {receipt:?}"
        );
        assert!(receipt.logical_source_failures.is_empty(), "{receipt:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Claude, "peer-changed"),
            vec!["pc first", "pc second"]
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Claude, "peer-unchanged"),
            vec!["pu first"]
        );
        let expected_rc = if at == RaceAt::Discovery {
            vec!["rc first", "rc second", "rc third"]
        } else {
            vec!["rc first", "rc second"]
        };
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Claude, "racing-changed"),
            expected_rc
        );

        let recovered = refresh(&index, &registry, true).unwrap();
        assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Claude, "racing-changed"),
            vec!["rc first", "rc second", "rc third"]
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Claude, "racing-unchanged"),
            vec!["ru first", "ru second"]
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Claude, "added"),
            vec!["added first"]
        );
    }
}

#[test]
fn pi_reappearing_deleted_session_and_new_alias_still_fail_closed() {
    for reappearing in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let racing = root.join("proj-a/racing.jsonl");
        let missing = root.join("proj-a/missing.jsonl");
        let peer = root.join("proj-b/peer.jsonl");
        write_jsonl(
            &racing,
            &[pi_header("pi-racing"), pi_message("r1", "racing old")],
        );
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

        append_jsonl(&racing, &pi_message("r2", "racing new"));
        append_jsonl(&peer, &pi_message("p2", "peer new"));
        if reappearing {
            fs::remove_file(&missing).unwrap();
        }
        let target_session = if reappearing {
            "pi-missing"
        } else {
            "pi-racing"
        };
        let added_alias = root.join("proj-c/alias.jsonl");
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            write_jsonl(
                &added_alias,
                &[
                    pi_header(target_session),
                    pi_message("x1", "divergent alias"),
                ],
            );
        });

        let result = refresh(&index, &registry, false);
        assert!(
            fired.load(Ordering::SeqCst),
            "Pi reappearing={reappearing}: hook did not fire"
        );
        assert_safe_source_changed_failure(
            result,
            &index,
            Some(&base),
            &format!("Pi reappearing={reappearing}"),
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-peer"),
            vec!["peer old"]
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-missing"),
            vec!["missing old"]
        );
    }
}

#[test]
fn pi_incomplete_tail_is_deferred_until_next_refresh() {
    for warm in [false, true] {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let index = temp.path().join("index");
        let racing = root.join("racing.jsonl");
        let peer = root.join("peer.jsonl");
        write_jsonl(
            &racing,
            &[pi_header("pi-racing"), pi_message("r1", "racing first")],
        );
        write_jsonl(
            &peer,
            &[pi_header("pi-peer"), pi_message("p1", "peer first")],
        );
        let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
        if warm {
            refresh(&index, &registry, false).unwrap();
        }

        // Write an unterminated second line before capture begins.
        let second = serde_json::to_vec(&pi_message("r2", "racing second")).unwrap();
        append_bytes(&racing, &second);
        append_jsonl(&peer, &pi_message("p2", "peer second"));
        let racing_clone = racing.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
            fired_clone.store(true, Ordering::SeqCst);
            append_bytes(&racing_clone, b"\n");
            append_jsonl(&racing_clone, &pi_message("r3", "racing third"));
        });

        let receipt = refresh(&index, &registry, false).unwrap();
        assert!(
            fired.load(Ordering::SeqCst),
            "warm={warm}: hook did not fire"
        );
        assert!(receipt.failed_routes.is_empty(), "warm={warm}: {receipt:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-peer"),
            vec!["peer first", "peer second"]
        );
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-racing"),
            vec!["racing first"]
        );

        let recovered = refresh(&index, &registry, false).unwrap();
        assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
        assert_eq!(
            indexed_bodies(&index, CaptureProvider::Pi, "pi-racing"),
            vec!["racing first", "racing second", "racing third"]
        );
    }
}

#[test]
fn pi_unchanged_session_receiving_live_append_mid_capture_publishes_peers() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let root = temp.path().join("sessions");
    let index = temp.path().join("index");
    let unchanged = root.join("proj-a/unchanged.jsonl");
    let peer = root.join("proj-b/peer.jsonl");
    write_jsonl(
        &unchanged,
        &[pi_header("pi-unchanged"), pi_message("u1", "unchanged 1")],
    );
    write_jsonl(&peer, &[pi_header("pi-peer"), pi_message("p1", "peer 1")]);
    let registry = registry_for(CaptureProvider::Pi, PI_SOURCE_FORMAT, &root);
    refresh(&index, &registry, false).unwrap();

    // Only peer changes before discovery; unchanged is reused at discovery and
    // receives a live append right before terminal revalidation.
    append_jsonl(&peer, &pi_message("p2", "peer 2"));
    let unchanged_clone = unchanged.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    set_before_jsonl_terminal_physical_revalidation_hook(root.clone(), move || {
        fired_clone.store(true, Ordering::SeqCst);
        append_jsonl(&unchanged_clone, &pi_message("u2", "unchanged 2"));
    });

    let receipt = refresh(&index, &registry, true).unwrap();
    assert!(fired.load(Ordering::SeqCst), "hook did not fire");
    assert!(receipt.failed_routes.is_empty(), "{receipt:?}");
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Pi, "pi-peer"),
        vec!["peer 1", "peer 2"]
    );
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Pi, "pi-unchanged"),
        vec!["unchanged 1"]
    );

    let recovered = refresh(&index, &registry, true).unwrap();
    assert!(recovered.failed_routes.is_empty(), "{recovered:?}");
    assert_eq!(
        indexed_bodies(&index, CaptureProvider::Pi, "pi-unchanged"),
        vec!["unchanged 1", "unchanged 2"]
    );
}

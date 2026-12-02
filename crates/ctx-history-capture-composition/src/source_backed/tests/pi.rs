use std::{fs, path::Path};

use ctx_history_capture_model::ProviderRootDefinition;
use ctx_history_source_discovery::{
    discover_provider_sources_with_context, DiscoveryContext, DiscoveryPlatform,
    DiscoveryPlatformDirs,
};

use super::*;

fn write_pi_session(path: &Path, session_id: &str, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(
        path,
        format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"{session_id}","timestamp":"2026-11-16T00:00:00.000Z","cwd":"/tmp/proj"}}"#,
                "\n",
                r#"{{"type":"message","id":"msg-1","parentId":null,"timestamp":"2026-11-16T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"{text}"}}],"timestamp":1794787201000}}}}"#,
                "\n"
            ),
            session_id = session_id,
            text = text,
        ),
    )
    .unwrap();
}

#[test]
fn two_configured_pi_roots_with_identical_filenames_and_session_ids_do_not_collide() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let home = temp.path().join("home");
    let cwd = temp.path().join("cwd");
    let root_a = temp.path().join("pi-root-a");
    let root_b = temp.path().join("pi-root-b");
    let data_root = temp.path().join("ctx-data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&cwd).unwrap();

    // Identical relative filenames and identical native session IDs under two
    // distinct configured Pi paths.
    write_pi_session(
        &root_a.join("--workspace--/session.jsonl"),
        "shared-pi-session-id",
        "alpha root body",
    );
    write_pi_session(
        &root_b.join("--workspace--/session.jsonl"),
        "shared-pi-session-id",
        "beta root body",
    );

    let roots = vec![
        ProviderRootDefinition {
            id: "pi-alpha".to_owned(),
            provider: CaptureProvider::Pi,
            path: root_a,
            group: None,
            kind: None,
        },
        ProviderRootDefinition {
            id: "pi-beta".to_owned(),
            provider: CaptureProvider::Pi,
            path: root_b,
            group: None,
            kind: None,
        },
    ];
    let context = DiscoveryContext::new(
        &home,
        &cwd,
        DiscoveryPlatform::Linux,
        DiscoveryPlatformDirs::default(),
    )
    .with_automatic_provider_discovery(false)
    .with_configured_provider_roots(roots);
    let probes = crate::test_provider_probes();
    let report = discover_provider_sources_with_context(&probes, &context);
    let build = build_automatic_source_backed_registry_from_report_with_probes(
        &probes, &context, &data_root, report,
    );
    assert!(build.issues.is_empty(), "{:?}", build.issues);
    assert_eq!(build.executable_route_count(), 2);

    let index = data_root.join("search/lexical");
    let receipt = refresh_source_backed_generation(
        &index,
        &build.registry,
        WriterOptions {
            indexer_threads: 1,
            memory_bytes: 32 * 1024 * 1024,
        },
    )
    .unwrap();
    assert!(receipt.failed_routes.is_empty(), "{receipt:?}");
    assert!(receipt.logical_source_failures.is_empty(), "{receipt:?}");
    assert_eq!(receipt.sources.len(), 2);

    let verified = VerifiedIndex::open_pinned(&index).unwrap();
    let records: Vec<CoreRecord> = verified
        .try_manifest()
        .unwrap()
        .sources
        .iter()
        .flat_map(|source| {
            verified
                .core_source_event_page(source.observation().source(), None, 64)
                .unwrap()
                .items
                .into_iter()
                .map(|item| item.core_record)
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(records.len(), 2);
    let alpha = records
        .iter()
        .find(|record| record.content.normalized_body.as_deref() == Some("alpha root body"))
        .expect("alpha record must be published");
    let beta = records
        .iter()
        .find(|record| record.content.normalized_body.as_deref() == Some("beta root body"))
        .expect("beta record must be published");
    assert_ne!(alpha.session_id, beta.session_id);
    assert!(!alpha.source.exact_descriptor_eq(&beta.source));
    assert_eq!(
        alpha.provider_session_id.as_deref(),
        Some("shared-pi-session-id")
    );
    assert_eq!(
        beta.provider_session_id.as_deref(),
        Some("shared-pi-session-id")
    );
}

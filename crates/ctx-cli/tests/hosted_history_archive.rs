#[path = "hosted_history/support.rs"]
mod support;

use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use ctx_history_archive::{ArchiveIdentity, ImportBinding};
use ctx_history_index::VerifiedIndex;
use support::{failure, seed_history, success, Sandbox};

#[test]
fn export_verify_restore_roundtrip_retains_missing_time_and_structured_content() {
    let source = Sandbox::new();
    let expected = seed_history(&source);
    let exported = success(
        source
            .command()
            .args([
                "archive",
                "export",
                "--origin",
                "synthetic-origin",
                "--output",
            ])
            .arg(source.path("snapshot"))
            .arg("--format=json"),
    );
    assert_eq!(exported["manifest"]["records"], 1);
    let verified = success(
        source
            .command()
            .args(["archive", "verify"])
            .arg(source.path("snapshot"))
            .arg("--format=json"),
    );
    assert_eq!(verified["manifest"], exported["manifest"]);

    // Transport location and original provider/index availability are irrelevant.
    let destination = Sandbox::new();
    fs::rename(source.path("snapshot"), destination.path("moved-snapshot")).unwrap();
    fs::remove_dir_all(source.path("history")).unwrap();
    let restored = success(
        destination
            .command()
            .args(["archive", "restore"])
            .arg(destination.path("moved-snapshot"))
            .arg("--format=json"),
    );
    assert_eq!(restored["receipt"]["imported_members"], 1);
    let repeated = success(
        destination
            .command()
            .args(["archive", "restore"])
            .arg(destination.path("moved-snapshot"))
            .arg("--format=json"),
    );
    assert_eq!(repeated["receipt"]["imported_members"], 0);
    assert_eq!(repeated["receipt"]["unchanged_members"], 1);

    let binding = ImportBinding {
        namespace: "personal".to_owned(),
        identity: ArchiveIdentity {
            origin: "synthetic-origin".to_owned(),
            view: "personal".to_owned(),
        },
    };
    let id = ctx_history_archive::mapped_event_local(
        &binding,
        expected.source.provider(),
        expected.session_id,
        expected.event_id,
    )
    .unwrap();
    let index = VerifiedIndex::open_pinned(destination.path("history/search/lexical")).unwrap();
    let actual = index.core_record_by_id(id.as_uuid()).unwrap().unwrap();
    assert_eq!(actual.occurred_at_unix_ms, None);
    assert_eq!(actual.native_event_id, None);
    assert_eq!(actual.content, expected.content);
    drop(index);
    fs::remove_dir_all(destination.path("moved-snapshot")).unwrap();
    let reexported = success(
        destination
            .command()
            .args([
                "archive",
                "export",
                "--origin",
                "synthetic-origin",
                "--output",
            ])
            .arg(destination.path("reexported-snapshot"))
            .arg("--format=json"),
    );
    assert_eq!(
        reexported["manifest"]["identity"],
        exported["manifest"]["identity"]
    );
    assert_eq!(
        reexported["manifest"]["inventory_sha256"],
        exported["manifest"]["inventory_sha256"]
    );
    let wrong_origin = failure(
        destination
            .command()
            .args([
                "archive",
                "export",
                "--origin",
                "different-origin",
                "--output",
            ])
            .arg(destination.path("relabeled-snapshot"))
            .arg("--format=json"),
    );
    assert_eq!(wrong_origin["error"]["code"], "invalid_archive");
    let message = wrong_origin["error"]["message"].as_str().unwrap();
    assert!(message.contains("--origin") && message.contains("--view"));
    assert!(message.contains("cannot be relabeled"));
    assert!(!destination.path("relabeled-snapshot").exists());
    let search = success(destination.command().args([
        "search",
        "observatory",
        "--backend",
        "lexical",
        "--refresh",
        "off",
        "--format=json",
    ]));
    assert!(search
        .to_string()
        .contains("portable meadow observatory fixture"));
}

#[test]
fn malformed_archive_fails_without_creating_local_storage() {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.path("archive")).unwrap();
    fs::write(sandbox.path("archive/manifest.json"), b"{}").unwrap();
    failure(
        sandbox
            .command()
            .args(["archive", "verify"])
            .arg(sandbox.path("archive"))
            .arg("--format=json"),
    );
    failure(
        sandbox
            .command()
            .args(["archive", "restore"])
            .arg(sandbox.path("archive"))
            .arg("--format=json"),
    );
    assert!(!sandbox.path("history").exists());
}

#[test]
fn corrupt_member_does_not_change_already_restored_history() {
    let sandbox = Sandbox::new();
    seed_history(&sandbox);
    success(
        sandbox
            .command()
            .args([
                "archive",
                "export",
                "--origin",
                "synthetic-origin",
                "--output",
            ])
            .arg(sandbox.path("snapshot"))
            .arg("--format=json"),
    );
    let destination = Sandbox::new();
    let restored = success(
        destination
            .command()
            .args(["archive", "restore"])
            .arg(sandbox.path("snapshot"))
            .arg("--format=json"),
    );
    let member = fs::read_dir(sandbox.path("snapshot/members"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(member, b"corrupt normalized bytes\n").unwrap();
    failure(
        destination
            .command()
            .args(["archive", "restore"])
            .arg(sandbox.path("snapshot"))
            .arg("--format=json"),
    );
    let index = VerifiedIndex::open_pinned(destination.path("history/search/lexical")).unwrap();
    assert_eq!(
        index.generation_id(),
        restored["receipt"]["generation_id"].as_str().unwrap()
    );
}

#[test]
fn restored_root_stays_archive_only_through_default_and_wait_refresh() {
    let source = Sandbox::new();
    seed_history(&source);
    success(
        source
            .command()
            .args([
                "archive",
                "export",
                "--origin",
                "archive-refresh-fixture",
                "--output",
            ])
            .arg(source.path("snapshot"))
            .arg("--format=json"),
    );

    let destination = Sandbox::new();
    let sessions = destination.path("home/.codex/sessions/2026/09/01");
    fs::create_dir_all(&sessions).unwrap();
    let native_records = [
        serde_json::json!({
            "timestamp": "2026-09-01T12:00:00Z", "type": "session_meta",
            "payload": {
                "id": "019faaaa-0000-7000-8000-000000000456",
                "timestamp": "2026-09-01T12:00:00Z", "cwd": destination.root(),
                "originator": "codex_cli_rs", "cli_version": "0.1.0",
                "source": "cli", "model_provider": "openai"
            }
        }),
        serde_json::json!({
            "timestamp": "2026-09-01T12:00:01Z", "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": [{
                "type": "input_text", "text": "unrelatednativeasteroid fixture"
            }]}
        }),
    ];
    fs::write(
        sessions.join("rollout-archive-refresh.jsonl"),
        native_records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>(),
    )
    .unwrap();

    // Prove this provider is discoverable through ordinary native-root refresh.
    // Keep this native control's managed state separate from the archive destination.
    // Manual indexing still permits the explicit finite worker for --refresh wait.
    let native_root = destination.path("native-history");
    let native_managed_root = destination.path("home/.ctx");
    fs::create_dir(&native_root).unwrap();
    fs::write(
        native_root.join("config.toml"),
        "[indexing]\nmode = \"manual\"\n",
    )
    .unwrap();
    let native_cleanup = WorkerCleanup {
        sandbox: &destination,
        root: native_root.clone(),
        managed_root: native_managed_root.clone(),
    };
    let native = success(
        destination
            .command()
            .env("CTX_DATA_ROOT", &native_managed_root)
            .env_remove("CTX_DAEMON_AUTOSTART_OFF")
            .arg("--data-root")
            .arg(&native_root)
            .args([
                "search",
                "unrelatednativeasteroid",
                "--refresh",
                "wait",
                "--format=json",
            ]),
    );
    assert!(native
        .to_string()
        .contains("unrelatednativeasteroid fixture"));
    let native_config = fs::read(native_root.join("config.toml")).unwrap();
    failure(
        destination
            .command()
            .arg("--data-root")
            .arg(&native_root)
            .args(["archive", "restore"])
            .arg(source.path("snapshot"))
            .arg("--format=json"),
    );
    assert_eq!(
        fs::read(native_root.join("config.toml")).unwrap(),
        native_config
    );
    drop(native_cleanup);
    // The native positive control owns installation coordination in sandbox HOME.
    assert!(destination.path("home/.ctx/daemon-installations").is_dir());

    let restored = success(
        destination
            .command()
            .args(["archive", "restore"])
            .arg(source.path("snapshot"))
            .arg("--format=json"),
    );
    let archive_cleanup = WorkerCleanup {
        sandbox: &destination,
        root: destination.path("history"),
        managed_root: destination.path("history"),
    };
    for refresh in [None, Some("wait")] {
        let mut command = destination.command();
        command.env_remove("CTX_DAEMON_AUTOSTART_OFF").args([
            "search",
            "observatory",
            "--format=json",
        ]);
        if let Some(refresh) = refresh {
            command.args(["--refresh", refresh]);
        }
        let found = success(&mut command);
        assert!(found
            .to_string()
            .contains("portable meadow observatory fixture"));
        assert!(
            !destination.path("history/daemon").exists(),
            "archive-only search must not start a native refresh worker"
        );
        let absent = success(destination.command().args([
            "search",
            "unrelatednativeasteroid",
            "--refresh",
            "off",
            "--format=json",
        ]));
        assert!(absent["results"].as_array().unwrap().is_empty());
        let repeated = success(
            destination
                .command()
                .args(["archive", "restore"])
                .arg(source.path("snapshot"))
                .arg("--format=json"),
        );
        assert_eq!(repeated["receipt"]["imported_members"], 0);
        assert_eq!(repeated["receipt"]["unchanged_members"], 1);
        assert_eq!(
            repeated["receipt"]["generation_id"],
            restored["receipt"]["generation_id"]
        );
    }
    drop(archive_cleanup);
    // Only the native control's coordination directory is allowed here: no
    // fallback history index, daemon, config, or provider catalog in managed HOME.
    for entry in fs::read_dir(destination.path("home/.ctx")).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(
            entry.file_name(),
            "daemon-installations",
            "unexpected managed-root state: {}",
            entry.path().display()
        );
        assert!(entry.file_type().unwrap().is_dir());
    }
}

/// Always stop task-owned finite/background workers, including on assertion failure.
struct WorkerCleanup<'a> {
    sandbox: &'a Sandbox,
    root: PathBuf,
    managed_root: PathBuf,
}

impl WorkerCleanup<'_> {
    fn stop(&self) -> Result<(), String> {
        let stopped = self
            .sandbox
            .command()
            .env("CTX_DATA_ROOT", &self.managed_root)
            .timeout(Duration::from_secs(12))
            .arg("--data-root")
            .arg(&self.root)
            .args(["daemon", "disable", "--format=json"])
            .output()
            .map_err(|error| format!("stop fixture worker: {error}"))?;
        if !stopped.status.success() {
            return Err(format!(
                "stop fixture worker: {}",
                String::from_utf8_lossy(&stopped.stderr)
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = self
                .sandbox
                .command()
                .env("CTX_DATA_ROOT", &self.managed_root)
                .timeout(Duration::from_secs(2))
                .arg("--data-root")
                .arg(&self.root)
                .args(["daemon", "status", "--format=json"])
                .output()
                .map_err(|error| format!("inspect fixture worker: {error}"))?;
            if output.status.success()
                && serde_json::from_slice::<serde_json::Value>(&output.stdout)
                    .is_ok_and(|status| status["daemon"]["running"] == false)
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("fixture worker did not stop".to_owned());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for WorkerCleanup<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            if std::thread::panicking() {
                eprintln!("fixture cleanup failed: {error}");
            } else {
                panic!("fixture cleanup failed: {error}");
            }
        }
    }
}

#[test]
fn local_restore_resolves_only_links_in_its_origin_and_view() {
    const PARENT: &str = "019fb000-0000-7000-8000-000000000200";
    const CHILD_TEXT: &str = "meadow observatory child says <keep> & [literal]";
    let source = Sandbox::new();
    let projects = source.path("home/.claude/projects");
    let project = projects.join("example");
    let children = project.join(PARENT).join("subagents");
    fs::create_dir_all(&children).unwrap();
    for (path, id, cwd, message) in [
        (
            project.join(format!("{PARENT}.jsonl")),
            "019fb000-0000-7000-8000-000000000201",
            "/example/parent",
            "meadow observatory parent",
        ),
        (
            children.join("agent-example.jsonl"),
            "019fb000-0000-7000-8000-000000000202",
            "/example/child",
            CHILD_TEXT,
        ),
    ] {
        let row = serde_json::json!({
            "type": "user", "uuid": id, "sessionId": PARENT, "cwd": cwd,
            "timestamp": "2026-08-17T00:00:00Z",
            "message": {"role": "user", "content": message}
        });
        fs::write(path, format!("{row}\n")).unwrap();
    }
    ctx_history_platform::platform_security::create_private_directory_all(&source.path("history"))
        .unwrap();
    source.private_file(
        "history/config.toml",
        b"[indexing]\nmode = 'manual'\n[sources]\nautomatic = false\n[search]\nsemantic = false\n",
    );
    success(
        source
            .command()
            .env_remove("CTX_DAEMON_AUTOSTART_OFF")
            .args(["import", "--provider", "claude", "--path"])
            .arg(projects)
            .arg("--format=json"),
    );

    let native =
        success(
            source
                .command()
                .args(["list", "events", "--content", "text", "--format=json"]),
        );
    let native_events = native["events"].as_array().unwrap();
    let native_parent = native_events
        .iter()
        .find(|event| event["provider_session_id"] == PARENT)
        .unwrap();
    let native_child = native_events
        .iter()
        .find(|event| event["text"] == CHILD_TEXT)
        .unwrap();
    assert_ne!(
        native_parent["ctx_source_id"],
        native_child["ctx_source_id"]
    );
    assert_eq!(
        native_child["parent_ctx_session_id"],
        native_parent["ctx_session_id"]
    );
    assert_eq!(
        native_child["root_ctx_session_id"],
        native_parent["ctx_session_id"]
    );

    for (origin, view, workspace, archive) in [
        ("laptop", "personal", "/example/child", "child"),
        ("laptop", "personal", "/example/parent", "parent"),
        ("desktop", "personal", "/example/parent", "other-parent"),
        ("laptop", "work", "/example/parent", "other-view"),
    ] {
        let exported = success(
            source
                .command()
                .args([
                    "archive",
                    "export",
                    "--origin",
                    origin,
                    "--view",
                    view,
                    "--workspace",
                    workspace,
                    "--output",
                ])
                .arg(source.path(archive))
                .arg("--format=json"),
        );
        assert_eq!(exported["manifest"]["members"], 1);
    }

    let destination = Sandbox::new();
    let restore = |archive: &str| {
        let mut command = destination.command();
        command
            .args(["archive", "restore"])
            .arg(source.path(archive))
            .arg("--format=json");
        command
    };

    let load_events = |filter: &[&str]| {
        success(
            destination
                .command()
                .args(["list", "events", "--content", "text", "--format=json"])
                .args(filter),
        )
    };
    let child_receipt = success(&mut restore("child"));
    assert_eq!(child_receipt["receipt"]["imported_members"], 1);
    let first = load_events(&["--provider", "claude"]);
    let child = &first["events"][0];
    let child_id = &child["ctx_session_id"];
    let parent_id = child["parent_ctx_session_id"].as_str().unwrap();
    assert_eq!(child["root_ctx_session_id"], parent_id);
    assert_ne!(child_id, &native_child["ctx_session_id"]);
    assert_ne!(parent_id, native_parent["ctx_session_id"].as_str().unwrap());
    assert_eq!(child["text"], CHILD_TEXT);
    assert_eq!(child["session_relationship"], "delegated");
    assert_eq!(child["source_format"], "ctx_archive_v1");
    assert_eq!(child["archive_provenance"]["origin"], "laptop");
    assert_eq!(child["archive_provenance"]["view"], "personal");
    assert_eq!(
        child["archive_provenance"]["label_authority"],
        "archive_creator"
    );

    success(&mut restore("other-parent"));
    success(&mut restore("other-view"));
    success(&mut restore("parent"));
    success(&mut restore("child"));
    let before_parent = load_events(&[]);
    let before_parent = before_parent["events"].as_array().unwrap();
    assert_eq!(before_parent.len(), 4);
    assert!(before_parent
        .iter()
        .any(|event| event["ctx_session_id"] == parent_id));
    assert!(before_parent
        .iter()
        .all(|event| event["provider"] == "claude"));

    let parent_receipt = success(&mut restore("parent"));
    let sessions =
        success(
            destination
                .command()
                .args(["sessions", "--provider", "claude", "--format=json"]),
        );
    let sessions = sessions["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 4);
    let parent = sessions
        .iter()
        .find(|session| session["ctx_session_id"] == parent_id)
        .unwrap();
    assert_eq!(parent["archive_provenance"]["origin"], "laptop");
    assert_eq!(parent["provider_session_id"], PARENT);

    let related = load_events(&[
        "--provider",
        "claude",
        "--parent-session",
        parent_id,
        "--root-session",
        parent_id,
    ]);
    let related = related["events"].as_array().unwrap();
    assert_eq!(related.len(), 1);
    assert_eq!(&related[0]["ctx_session_id"], child_id);
    assert_eq!(related[0]["text"], CHILD_TEXT);

    let matches = success(
        destination
            .command()
            .env(
                "CLAUDE_CODE_SESSION_ID",
                format!("{PARENT}/subagents/agent-example"),
            )
            .args([
                "search",
                "meadow observatory",
                "--provider",
                "claude",
                "--events",
                "--backend",
                "lexical",
                "--refresh",
                "off",
                "--format=json",
            ]),
    );
    assert_eq!(matches["results"].as_array().unwrap().len(), 4);
    for archive in ["child", "parent"] {
        let replay = success(&mut restore(archive));
        assert_eq!(replay["receipt"]["imported_members"], 0);
        assert_eq!(replay["receipt"]["unchanged_members"], 1);
        assert_eq!(
            replay["receipt"]["generation_id"],
            parent_receipt["receipt"]["generation_id"]
        );
    }
}

#[test]
fn manual_archive_reports_intentionally_disabled_refresh() {
    let source = Sandbox::new();
    seed_history(&source);
    let snapshot = source.path("portable-snapshot");
    success(
        source
            .command()
            .args([
                "archive",
                "export",
                "--origin",
                "synthetic-origin",
                "--output",
            ])
            .arg(&snapshot)
            .arg("--format=json"),
    );
    let destination = Sandbox::new();
    success(
        destination
            .command()
            .args(["archive", "restore"])
            .arg(&snapshot)
            .arg("--format=json"),
    );

    let status = success(destination.command().args(["status", "--format=json"]));
    assert_eq!(status["indexing"]["mode"], "manual");
    assert_eq!(status["lexical"]["status"], "ready");
    assert_eq!(status["daemon"]["status"], "disabled");
    assert_eq!(
        status["refresh"],
        serde_json::json!({"status": "disabled", "reason": "archive_owned"})
    );
    let doctor = success(destination.command().args(["doctor", "--format=json"]));
    assert_eq!(doctor["ok"], true, "{doctor}");
    assert_eq!(doctor["source_epoch"]["refresh"], status["refresh"]);

    for args in [["status"], ["doctor"]] {
        let output = destination.command().args(args).assert().success();
        let human = String::from_utf8_lossy(&output.get_output().stdout);
        assert!(!human.contains("daemon unavailable"), "{human}");
        assert!(!human.contains("History refresh is unavailable"), "{human}");
        assert!(
            !human.contains("history service needs attention"),
            "{human}"
        );
    }
    let wait = success(destination.command().args([
        "index",
        "wait",
        "--timeout-seconds",
        "2",
        "--format=json",
    ]));
    assert_eq!(wait["status"], "ready");
    assert_eq!(wait["readiness"]["refresh"]["status"], "disabled");
    assert!(!destination.path("history/daemon").exists());
    assert!(!destination.path("history/search/attribution").exists());

    let config = destination.path("history/config.toml");
    let manual = fs::read_to_string(&config).unwrap();
    let automatic = manual.replace("\"manual\"", "\"auto\"");
    assert_ne!(manual, automatic);
    fs::write(config, automatic).unwrap();
    let status = success(destination.command().args(["status", "--format=json"]));
    assert_eq!(status["indexing"]["mode"], "auto");
    assert_eq!(status["refresh"]["reason"], "daemon_unavailable");
}

#[test]
fn legacy_restore_refusal_leaves_config_untouched() {
    let source = Sandbox::new();
    seed_history(&source);
    let snapshot = source.path("portable-snapshot");
    success(
        source
            .command()
            .args([
                "archive",
                "export",
                "--origin",
                "synthetic-origin",
                "--output",
            ])
            .arg(&snapshot)
            .arg("--format=json"),
    );

    let destination = Sandbox::new();
    fs::create_dir_all(destination.path("history")).unwrap();
    let config = destination.private_file(
        "history/config.toml",
        b"[indexing]\nmode = \"auto\"\n[sources]\nautomatic = true\n",
    );
    destination.private_file(
        "history/archive-root.json",
        br#"{"archive_root_version":1}"#,
    );
    let before = fs::read(&config).unwrap();

    let error = failure(
        destination
            .command()
            .args(["archive", "restore"])
            .arg(&snapshot)
            .arg("--format=json"),
    );
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("v2.6.0"));
    assert_eq!(fs::read(config).unwrap(), before);
}

#[path = "hosted_history/archive_provenance.rs"]
mod archive_provenance;

#[path = "hosted_history/archive_selection.rs"]
mod archive_selection;

#[cfg(target_os = "linux")]
#[path = "hosted_history/archive_selection_signal.rs"]
mod archive_selection_signal;

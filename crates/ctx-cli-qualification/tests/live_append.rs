#[path = "../../ctx-cli-contract-tests/tests/contracts/support/mod.rs"]
mod support;

use std::{
    io::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use support::*;

fn ctx_for_import(temp: &TempDir) -> Command {
    let binary = support::copied_ctx_binary(temp);
    let mut command = support::ctx_from_binary(temp, &binary);
    command.env_remove("CTX_DAEMON_AUTOSTART_OFF");
    command.env("CTX_DAEMON_AUTOSTART_EXE", binary);
    command
}

struct StopWriterGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StopWriterGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn configure_manual_import(temp: &TempDir) {
    fs::create_dir_all(data_root(temp)).unwrap();
    fs::write(
        data_root(temp).join("config.toml"),
        "[indexing]\nmode = \"manual\"\n[search]\nsemantic = false\n",
    )
    .unwrap();
}

fn run_explicit_incremental_import(temp: &TempDir, provider: &str, path: &Path) -> Value {
    let mut command = ctx_for_import(temp);
    command
        .args([
            "import",
            "--incremental",
            "--provider",
            provider,
            "--no-blame",
            "--format",
            "json",
            "--progress",
            "none",
            "--path",
        ])
        .arg(path)
        .timeout(Duration::from_secs(30));
    let report = json_output(&mut command);
    assert_eq!(report["outcome"], "success", "{report:#}");
    assert_eq!(
        report["totals"]["failed_sources"].as_u64(),
        Some(0),
        "{report:#}"
    );
    report
}

fn assert_searchable(temp: &TempDir, marker: &str) {
    let found = json_output(ctx_for_import(temp).args([
        "search",
        marker,
        "--refresh=off",
        "--format=json",
    ]));
    assert!(
        !found["results"].as_array().unwrap().is_empty(),
        "expected {marker:?} in search results: {found:#}"
    );
}

#[test]
fn cli_claude_incremental_explicit_path_under_live_append_and_sessions_index_churn() {
    let temp = tempdir();
    configure_manual_import(&temp);

    let projects_root = temp.path().join("claude-projects-live");
    let project_a = projects_root.join("proj-alpha");
    let project_b = projects_root.join("proj-beta");
    fs::create_dir_all(&project_a).unwrap();
    fs::create_dir_all(&project_b).unwrap();

    let live_session = project_a.join("claude-live-session.jsonl");
    let peer_1 = project_a.join("claude-peer-one.jsonl");
    let peer_2 = project_b.join("claude-peer-two.jsonl");
    let peer_3 = project_b.join("claude-peer-three.jsonl");

    let claude_line = |session_id: &str, uuid: &str, text: &str| {
        json!({
            "type": "user",
            "uuid": uuid,
            "sessionId": session_id,
            "timestamp": "2026-08-18T01:00:00Z",
            "message": { "role": "user", "content": text }
        })
        .to_string()
    };

    fs::write(
        &live_session,
        format!(
            "{}\n",
            claude_line("claude-live-session", "u-init", "claudeliveprefix1228")
        ),
    )
    .unwrap();
    fs::write(
        &peer_1,
        format!(
            "{}\n",
            claude_line("claude-peer-one", "p1", "claudepeerone1228")
        ),
    )
    .unwrap();
    fs::write(
        &peer_2,
        format!(
            "{}\n",
            claude_line("claude-peer-two", "p2", "claudepeertwo1228")
        ),
    )
    .unwrap();
    fs::write(
        &peer_3,
        format!(
            "{}\n",
            claude_line("claude-peer-three", "p3", "claudepeerthree1228")
        ),
    )
    .unwrap();
    fs::write(project_a.join("sessions-index.json"), b"{\"version\":1}\n").unwrap();

    // Baseline import so the incremental path is exercised under live churn too.
    run_explicit_incremental_import(&temp, "claude", &projects_root);

    // Update peer sessions before starting the live writer.
    writeln!(
        fs::OpenOptions::new().append(true).open(&peer_1).unwrap(),
        "{}",
        claude_line("claude-peer-one", "p1-b", "claudepeeroneupdated1228")
    )
    .unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&peer_2).unwrap(),
        "{}",
        claude_line("claude-peer-two", "p2-b", "claudepeertwoupdated1228")
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);
    let live_writer = live_session.clone();
    let project_writer = project_a.clone();
    let handle = std::thread::spawn(move || {
        let mut seq = 0_u64;
        while !stop_writer.load(Ordering::Relaxed) {
            if let Ok(mut file) = fs::OpenOptions::new().append(true).open(&live_writer) {
                let _ = writeln!(
                    file,
                    "{}",
                    json!({
                        "type": "user",
                        "uuid": format!("u-live-{seq}"),
                        "sessionId": "claude-live-session",
                        "timestamp": "2026-08-18T01:00:01Z",
                        "message": { "role": "user", "content": format!("claudelivestream{seq}") }
                    })
                );
            }
            let tmp = project_writer.join(format!("sessions-index.json.tmp.{seq}"));
            let index_file = project_writer.join("sessions-index.json");
            if fs::write(&tmp, format!("{{\"version\":1,\"seq\":{seq}}}\n")).is_ok() {
                let _ = fs::rename(&tmp, &index_file);
            }
            let transient = project_writer.join(format!("churn-{seq}.tmp"));
            if fs::write(&transient, b"tmp").is_ok() {
                let _ = fs::remove_file(&transient);
            }
            seq = seq.saturating_add(1);
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let mut guard = StopWriterGuard {
        stop,
        handle: Some(handle),
    };

    // Exercise the exact Issue #1228 CLI invocation while the live writer runs.
    run_explicit_incremental_import(&temp, "claude", &projects_root);

    // Stop the writer, append a final known marker, and confirm catch-up.
    guard.stop.store(true, Ordering::Relaxed);
    if let Some(handle) = guard.handle.take() {
        handle.join().unwrap();
    }
    for marker in [
        "claudeliveprefix1228",
        "claudepeerone1228",
        "claudepeeroneupdated1228",
        "claudepeertwo1228",
        "claudepeertwoupdated1228",
        "claudepeerthree1228",
    ] {
        assert_searchable(&temp, marker);
    }

    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&live_session)
            .unwrap(),
        "{}",
        claude_line("claude-live-session", "u-final", "claudelivefinal1228")
    )
    .unwrap();
    run_explicit_incremental_import(&temp, "claude", &projects_root);
    assert_searchable(&temp, "claudelivefinal1228");
}

#[test]
fn cli_pi_and_codex_explicit_paths_tolerate_live_append_and_sibling_churn() {
    // 1. Pi explicit single-file and directory `--path` under live append + sibling churn.
    {
        let temp = tempdir();
        configure_manual_import(&temp);
        let pi_root = temp.path().join("pi-sessions-live");
        fs::create_dir_all(&pi_root).unwrap();
        let live_pi = pi_root.join("live-pi.jsonl");
        let peer_pi = pi_root.join("peer-pi.jsonl");

        let pi_header = |id: &str| {
            json!({
                "type": "session",
                "version": 3,
                "id": id,
                "timestamp": "2026-08-18T01:00:00Z",
                "cwd": "/repo/app"
            })
            .to_string()
        };
        let pi_msg = |id: &str, text: &str| {
            json!({
                "type": "message",
                "id": id,
                "timestamp": "2026-08-18T01:00:01Z",
                "message": { "role": "user", "content": text }
            })
            .to_string()
        };

        fs::write(
            &live_pi,
            format!(
                "{}\n{}\n",
                pi_header("pi-live-cli"),
                pi_msg("m0", "piliveprefix1228")
            ),
        )
        .unwrap();
        fs::write(
            &peer_pi,
            format!(
                "{}\n{}\n",
                pi_header("pi-peer-cli"),
                pi_msg("p0", "pipeercli1228")
            ),
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let live_writer = live_pi.clone();
        let dir_writer = pi_root.clone();
        let handle = std::thread::spawn(move || {
            let mut seq = 0_u64;
            while !stop_writer.load(Ordering::Relaxed) {
                if let Ok(mut file) = fs::OpenOptions::new().append(true).open(&live_writer) {
                    let _ = writeln!(
                        file,
                        "{}",
                        json!({
                            "type": "message",
                            "id": format!("live-{seq}"),
                            "timestamp": "2026-08-18T01:00:02Z",
                            "message": { "role": "user", "content": format!("pilivestream{seq}") }
                        })
                    );
                }
                let tmp = dir_writer.join(format!("sessions-index.json.tmp.{seq}"));
                let idx = dir_writer.join("sessions-index.json");
                if fs::write(&tmp, format!("{{\"seq\":{seq}}}\n")).is_ok() {
                    let _ = fs::rename(&tmp, &idx);
                }
                seq = seq.saturating_add(1);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let mut guard = StopWriterGuard {
            stop,
            handle: Some(handle),
        };

        // Explicit single-file `--path` (exercises `certified_jsonl_value_matching` + `source_stats`).
        let file_temp = tempdir();
        configure_manual_import(&file_temp);
        run_explicit_incremental_import(&file_temp, "pi", &live_pi);
        // Explicit directory `--path` (exercises `source_stats` directory churn + frozen discovery).
        run_explicit_incremental_import(&temp, "pi", &pi_root);

        guard.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = guard.handle.take() {
            handle.join().unwrap();
        }
        assert_searchable(&file_temp, "piliveprefix1228");
        assert_searchable(&temp, "piliveprefix1228");
        assert_searchable(&temp, "pipeercli1228");
    }

    // 2. Codex explicit single-file and directory `--path` under live append + sibling churn.
    {
        let temp = tempdir();
        configure_manual_import(&temp);
        let codex_root = temp.path().join("codex-sessions-live");
        let dated = codex_root.join("2026/08/18");
        fs::create_dir_all(&dated).unwrap();
        let live_id = "019fb000-0000-7000-8000-000000005001";
        let peer_id = "019fb000-0000-7000-8000-000000005002";
        let live_codex = dated.join(format!("rollout-2026-08-18T01-00-00-{live_id}.jsonl"));
        let peer_codex = dated.join(format!("rollout-2026-08-18T01-00-00-{peer_id}.jsonl"));

        let codex_meta = |id: &str| {
            json!({
                "timestamp": "2026-08-18T01:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "timestamp": "2026-08-18T01:00:00Z",
                    "cwd": "/repo/app",
                    "originator": "codex-cli",
                    "cli_version": "0.200.0",
                    "source": "cli",
                    "model_provider": "openai"
                }
            })
            .to_string()
        };
        let codex_msg = |text: &str| {
            json!({
                "timestamp": "2026-08-18T01:00:01Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": text }]
                }
            })
            .to_string()
        };

        fs::write(
            &live_codex,
            format!(
                "{}\n{}\n",
                codex_meta(live_id),
                codex_msg("codexliveprefix1228")
            ),
        )
        .unwrap();
        fs::write(
            &peer_codex,
            format!(
                "{}\n{}\n",
                codex_meta(peer_id),
                codex_msg("codexpeercli1228")
            ),
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let live_writer = live_codex.clone();
        let dir_writer = dated.clone();
        let handle = std::thread::spawn(move || {
            let mut seq = 0_u64;
            while !stop_writer.load(Ordering::Relaxed) {
                if let Ok(mut file) = fs::OpenOptions::new().append(true).open(&live_writer) {
                    let _ = writeln!(
                        file,
                        "{}",
                        json!({
                            "timestamp": "2026-08-18T01:00:02Z",
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "role": "user",
                                "content": [{ "type": "input_text", "text": format!("codexlivestream{seq}") }]
                            }
                        })
                    );
                }
                let tmp = dir_writer.join(format!("sessions-index.json.tmp.{seq}"));
                let idx = dir_writer.join("sessions-index.json");
                if fs::write(&tmp, format!("{{\"seq\":{seq}}}\n")).is_ok() {
                    let _ = fs::rename(&tmp, &idx);
                }
                seq = seq.saturating_add(1);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let mut guard = StopWriterGuard {
            stop,
            handle: Some(handle),
        };

        // Explicit single-file `--path` (exercises `codex_explicit_jsonl_source_format` + `catalog_codex_explicit_session_opened` + `source_stats`).
        let file_temp = tempdir();
        configure_manual_import(&file_temp);
        run_explicit_incremental_import(&file_temp, "codex", &live_codex);
        // Explicit directory `--path`.
        run_explicit_incremental_import(&temp, "codex", &codex_root);

        guard.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = guard.handle.take() {
            handle.join().unwrap();
        }
        assert_searchable(&file_temp, "codexliveprefix1228");
        assert_searchable(&temp, "codexliveprefix1228");
        assert_searchable(&temp, "codexpeercli1228");
    }
}

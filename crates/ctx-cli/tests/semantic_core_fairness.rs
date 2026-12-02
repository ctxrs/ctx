mod support;

#[cfg(all(
    unix,
    any(
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64"),
            target_env = "gnu"
        ),
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "freebsd", target_arch = "x86_64")
    )
))]
mod unix {
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        process::{Child, Command as StdCommand, Stdio},
        sync::{
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
            mpsc, Arc, Mutex,
        },
        thread,
    };

    use super::support::*;

    const SPACE_ID: &str = "fairness-known-answer-space";
    const DIMENSIONS: usize = 4;
    const INITIAL_SOURCE_COUNT: usize = 12;

    struct DaemonGuard {
        child: Option<Child>,
    }

    impl DaemonGuard {
        fn assert_running(&mut self) {
            assert!(
                self.child
                    .as_mut()
                    .expect("running daemon child")
                    .try_wait()
                    .unwrap()
                    .is_none(),
                "daemon exited unexpectedly"
            );
        }
    }

    impl Drop for DaemonGuard {
        fn drop(&mut self) {
            if let Err(error) =
                terminate_and_reap_test_child(&mut self.child, "semantic-core-fairness daemon")
            {
                if thread::panicking() {
                    eprintln!("semantic-core-fairness daemon teardown also failed: {error}");
                } else {
                    panic!("semantic-core-fairness daemon teardown failed: {error}");
                }
            }
        }
    }

    struct MockSemanticServer {
        endpoint: String,
        stop: Arc<AtomicBool>,
        doc_embed_calls: Arc<AtomicUsize>,
        pace_ms: Arc<AtomicU64>,
        gate_hit_rx: mpsc::Receiver<usize>,
        gate_release_tx: Mutex<Option<mpsc::Sender<()>>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl MockSemanticServer {
        fn start(gate_on_doc_call: usize) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback mock server");
            let address = listener.local_addr().expect("mock server local_addr");
            listener
                .set_nonblocking(true)
                .expect("nonblocking mock listener");
            let stop = Arc::new(AtomicBool::new(false));
            let doc_embed_calls = Arc::new(AtomicUsize::new(0));
            let pace_ms = Arc::new(AtomicU64::new(0));
            let (gate_hit_tx, gate_hit_rx) = mpsc::channel();
            let (gate_release_tx, gate_release_rx) = mpsc::channel();
            let stop_flag = Arc::clone(&stop);
            let calls_counter = Arc::clone(&doc_embed_calls);
            let pace_counter = Arc::clone(&pace_ms);
            let thread = thread::spawn(move || {
                let mut gate_release = Some(gate_release_rx);
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = handle_http_connection(
                                stream,
                                &calls_counter,
                                &pace_counter,
                                gate_on_doc_call,
                                &gate_hit_tx,
                                &mut gate_release,
                            );
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                endpoint: format!("http://{address}"),
                stop,
                doc_embed_calls,
                pace_ms,
                gate_hit_rx,
                gate_release_tx: Mutex::new(Some(gate_release_tx)),
                thread: Some(thread),
            }
        }

        fn doc_embed_calls(&self) -> usize {
            self.doc_embed_calls.load(Ordering::SeqCst)
        }

        fn set_pace_ms(&self, ms: u64) {
            self.pace_ms.store(ms, Ordering::SeqCst);
        }

        fn release_gate(&self) {
            if let Some(tx) = self
                .gate_release_tx
                .lock()
                .expect("gate release lock")
                .take()
            {
                let _ = tx.send(());
            }
        }
    }

    impl Drop for MockSemanticServer {
        fn drop(&mut self) {
            self.release_gate();
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_http_connection(
        mut stream: TcpStream,
        doc_embed_calls: &AtomicUsize,
        pace_ms: &AtomicU64,
        gate_on_doc_call: usize,
        gate_hit_tx: &mpsc::Sender<usize>,
        gate_release: &mut Option<mpsc::Receiver<()>>,
    ) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                return Ok(());
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let first_line = header_text.lines().next().unwrap_or_default();
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let path = parts.next().unwrap_or_default();
        let content_length = header_text
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buffer.len() < header_end + content_length {
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let body = &buffer[header_end..header_end + content_length];

        let (status, response_body) = if method == "GET" && path == "/v2/contract" {
            (
                "200 OK",
                serde_json::to_vec(&json!({
                    "schema_version": 2,
                    "space_id": SPACE_ID,
                    "dimensions": DIMENSIONS,
                }))
                .unwrap(),
            )
        } else if method == "POST" && path == "/v2/embeddings" {
            let request: Value = serde_json::from_slice(body).unwrap();
            let input_kind = request["input_kind"].as_str().unwrap_or_default();
            if input_kind == "documents" {
                let call_number = doc_embed_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call_number == gate_on_doc_call {
                    let _ = gate_hit_tx.send(call_number);
                    if let Some(rx) = gate_release.take() {
                        let _ = rx.recv_timeout(Duration::from_secs(15));
                    }
                }
                let delay = pace_ms.load(Ordering::SeqCst);
                if delay > 0 {
                    thread::sleep(Duration::from_millis(delay));
                }
            }
            let embeddings = request["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|input| {
                    json!({
                        "id": input["id"],
                        "embedding": [1.0, 0.0, 0.0, 0.0],
                    })
                })
                .collect::<Vec<_>>();
            (
                "200 OK",
                serde_json::to_vec(&json!({
                    "schema_version": 2,
                    "space_id": SPACE_ID,
                    "dimensions": DIMENSIONS,
                    "request_id": request["request_id"],
                    "embeddings": embeddings,
                }))
                .unwrap(),
            )
        } else {
            ("404 Not Found", b"{}".to_vec())
        };

        let header = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            response_body.len()
        );
        stream.write_all(header.as_bytes())?;
        stream.write_all(&response_body)?;
        stream.flush()?;
        Ok(())
    }

    fn write_codex_session(temp: &TempDir, name: &str, session_id: &str, needle: &str) {
        let sessions = temp.path().join(".codex/sessions/2026/12/01");
        fs::create_dir_all(&sessions).unwrap();
        let payload = format!(
            concat!(
                "{{\"timestamp\":\"2026-12-01T12:00:00.000Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{session_id}\",\"timestamp\":\"2026-12-01T12:00:00.000Z\",\"cwd\":\"/repo/{session_id}\",\"originator\":\"codex-cli\",\"cli_version\":\"0.200.0\",\"source\":\"cli\",\"model_provider\":\"openai\"}}}}\n",
                "{{\"timestamp\":\"2026-12-01T12:00:01.000Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"Investigate {needle}\"}}]}}}}\n",
                "{{\"timestamp\":\"2026-12-01T12:00:02.000Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Resolved {needle} cleanly\"}}]}}}}\n"
            ),
            session_id = session_id,
            needle = needle,
        );
        fs::write(sessions.join(name), payload).unwrap();
    }

    fn write_semantic_config(temp: &TempDir, endpoint: &str) {
        let root = data_root(temp);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("config.toml"),
            format!(
                "[analytics]\nenabled = false\n\n[upgrade]\nauto = \"off\"\n\n[daemon]\nenabled = true\nmode = \"full\"\n\n[search]\nsemantic = true\n\n[semantic]\nexecutor = \"{endpoint}\"\nspace_id = \"{SPACE_ID}\"\ndimensions = {DIMENSIONS}\n"
            ),
        )
        .unwrap();
    }

    fn std_ctx_from_binary(temp: &TempDir, binary: &Path) -> StdCommand {
        let prepared = ctx_from_binary(temp, binary);
        let mut command = StdCommand::new(prepared.get_program());
        for (name, value) in prepared.get_envs() {
            match value {
                Some(value) => {
                    command.env(name, value);
                }
                None => {
                    command.env_remove(name);
                }
            }
        }
        command
    }

    fn spawn_daemon(temp: &TempDir, binary: &Path) -> DaemonGuard {
        let mut command = std_ctx_from_binary(temp, binary);
        let child = command
            .args(["daemon", "run", "--loop-interval-seconds", "60"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ctx daemon run");
        DaemonGuard { child: Some(child) }
    }

    fn read_json(path: PathBuf) -> Option<Value> {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    }

    fn wait_for(description: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out after {timeout:?} waiting for {description}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn search_hits(
        temp: &TempDir,
        binary: &Path,
        query: &str,
        backend: &str,
        refresh: &str,
    ) -> Value {
        let mut cmd = ctx_from_binary(temp, binary);
        cmd.args([
            "search",
            query,
            "--backend",
            backend,
            "--refresh",
            refresh,
            "--format=json",
        ]);
        json_output(&mut cmd)
    }

    #[test]
    fn core_refresh_admits_new_sessions_and_reports_truth_during_long_semantic_reembed() {
        let temp = tempdir();
        let binary = copied_ctx_binary(&temp);
        for index in 0..INITIAL_SOURCE_COUNT {
            write_codex_session(
                &temp,
                &format!("session-{index:02}.jsonl"),
                &format!("initial-session-{index:02}"),
                &format!("INITIAL_CORPUS_SEED_{index:02}"),
            );
        }

        let server = MockSemanticServer::start(2);
        write_semantic_config(&temp, &server.endpoint);

        let mut init = std_ctx_from_binary(&temp, &binary);
        let init_out = init
            .args(["setup", "--progress", "none"])
            .env("CTX_DAEMON_AUTOSTART_OFF", "1")
            .output()
            .expect("run setup");
        assert!(
            init_out.status.success(),
            "setup failed: {}",
            String::from_utf8_lossy(&init_out.stderr)
        );

        let mut daemon = spawn_daemon(&temp, &binary);
        let hit = server
            .gate_hit_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("semantic re-embed must reach second document embedding call");
        assert_eq!(hit, 2);
        daemon.assert_running();

        // While semantic catch-up is mid-reembed on call #2, append a new session
        // and submit an explicit `ctx search --refresh wait --backend lexical`.
        let explicit_needle = "KNOWN_ANSWER_EXPLICIT_REFRESH_1222";
        write_codex_session(
            &temp,
            "session-new-explicit.jsonl",
            "new-explicit-session",
            explicit_needle,
        );

        let mut search_cmd = std_ctx_from_binary(&temp, &binary);
        search_cmd.args([
            "search",
            explicit_needle,
            "--backend",
            "lexical",
            "--refresh",
            "wait",
            "--format=json",
        ]);
        let search_thread = thread::spawn(move || {
            let output = search_cmd
                .output()
                .expect("run foreground search --refresh wait");
            assert!(
                output.status.success(),
                "foreground search --refresh wait failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            serde_json::from_slice::<Value>(&output.stdout).expect("parse search JSON")
        });

        // Wait until the foreground search request has been queued on disk while
        // semantic call #2 is still holding the scheduler.
        let core_job_path = data_root(&temp).join("daemon/jobs/core-refresh.json");
        wait_for(
            "queued search Core refresh request",
            Duration::from_secs(10),
            || {
                read_json(core_job_path.clone()).is_some_and(|job| {
                    matches!(
                        job["request_state"].as_str(),
                        Some("admission_pending" | "queued")
                    ) && job["trigger"].as_str() == Some("search")
                })
            },
        );

        // Status and doctor must tell the truth: Core is waiting for semantic catch-up,
        // NOT "waiting for admission", and semantic reports real source progress.
        let status_json =
            json_output(ctx_from_binary(&temp, &binary).args(["status", "--format=json"]));
        assert_eq!(
            status_json["refresh"]["status"], "pending",
            "status JSON: {status_json:#}"
        );
        assert_eq!(
            status_json["refresh"]["reason"], "waiting_for_semantic_catch_up",
            "status must report waiting_for_semantic_catch_up instead of core_refresh_pending: {status_json:#}"
        );
        let sources_total = status_json["semantic"]["catch_up"]["sources_total"]
            .as_u64()
            .unwrap_or_else(|| panic!("semantic catch_up missing sources_total: {status_json:#}"));
        let sources_completed = status_json["semantic"]["catch_up"]["sources_completed"]
            .as_u64()
            .unwrap_or_else(|| {
                panic!("semantic catch_up missing sources_completed: {status_json:#}")
            });
        assert_eq!(sources_total, INITIAL_SOURCE_COUNT as u64);
        assert!(
            sources_completed < sources_total,
            "expected partial semantic progress while re-embed is running: {sources_completed}/{sources_total}"
        );

        let status_human_out = ctx_from_binary(&temp, &binary)
            .arg("status")
            .output()
            .expect("run ctx status");
        assert!(status_human_out.status.success());
        let status_human = String::from_utf8_lossy(&status_human_out.stdout);
        assert!(
            status_human.contains("waiting for semantic catch-up"),
            "human status must mention semantic catch-up wait, got:\n{status_human}"
        );
        assert!(
            !status_human.contains("waiting for admission"),
            "human status must not blame admission when waiting for semantic, got:\n{status_human}"
        );

        let doctor_json =
            json_output(ctx_from_binary(&temp, &binary).args(["doctor", "--format=json"]));
        let findings = doctor_json["findings"]
            .as_array()
            .expect("doctor findings array");
        assert!(
            findings.iter().any(|finding| {
                finding.as_str() == Some("refresh is pending (waiting_for_semantic_catch_up)")
            }),
            "doctor must report waiting_for_semantic_catch_up: {doctor_json:#}"
        );

        let semantic_status_out = ctx_from_binary(&temp, &binary)
            .args(["semantic", "status"])
            .output()
            .expect("run ctx semantic status");
        assert!(semantic_status_out.status.success());
        let semantic_status_human = String::from_utf8_lossy(&semantic_status_out.stdout);
        assert!(
            semantic_status_human.contains(&format!("/ {INITIAL_SOURCE_COUNT} sources")),
            "semantic status must display source traversal progress, got:\n{semantic_status_human}"
        );

        // Release the gate with a slow per-batch pace so finishing all 12 sources
        // would take >6 seconds, and assert the explicit Core refresh admits and
        // publishes BEFORE the full semantic re-embed finishes.
        server.set_pace_ms(600);
        server.release_gate();

        let search_packet = search_thread.join().expect("join search thread");
        let calls_when_explicit_finished = server.doc_embed_calls();
        let results = search_packet["results"]
            .as_array()
            .unwrap_or_else(|| panic!("search results array missing: {search_packet:#}"));
        assert!(
            !results.is_empty(),
            "explicit search --refresh wait must find newly appended session: {search_packet:#}"
        );
        assert!(
            calls_when_explicit_finished < INITIAL_SOURCE_COUNT,
            "Core refresh waited for all {INITIAL_SOURCE_COUNT} semantic sources instead of interleaving (embed calls observed: {calls_when_explicit_finished})"
        );
        let semantic_after_explicit =
            read_json(data_root(&temp).join("daemon/jobs/semantic-index.json"));
        assert_ne!(
            semantic_after_explicit
                .as_ref()
                .and_then(|job| job["status"].as_str()),
            Some("ready"),
            "semantic should still be catching up when Core publishes: {semantic_after_explicit:#?}"
        );

        // Now verify the watcher-driven dirty-route path (no explicit `--refresh wait`):
        // append another session while semantic is still pacing through remaining sources
        // and confirm lexical search observes it before semantic finishes.
        let watcher_needle = "KNOWN_ANSWER_WATCHER_DIRTY_1222";
        write_codex_session(
            &temp,
            "session-new-watcher.jsonl",
            "new-watcher-session",
            watcher_needle,
        );
        let mut calls_when_watcher_published = usize::MAX;
        wait_for(
            "watcher-driven dirty Core refresh during semantic catch-up",
            Duration::from_secs(10),
            || {
                let packet = search_hits(&temp, &binary, watcher_needle, "lexical", "off");
                let found = packet["results"]
                    .as_array()
                    .is_some_and(|results| !results.is_empty());
                if found {
                    calls_when_watcher_published = server.doc_embed_calls();
                }
                found
            },
        );
        assert!(
            calls_when_watcher_published < INITIAL_SOURCE_COUNT + 2,
            "watcher-driven Core refresh waited for the entire semantic re-embed (embed calls observed: {calls_when_watcher_published})"
        );

        // Remove artificial embedding delay and verify semantic does NOT starve:
        // it must converge cleanly to ready for all 14 sources (12 initial + 2 new).
        server.set_pace_ms(0);
        wait_for(
            "semantic convergence to ready",
            Duration::from_secs(20),
            || {
                let status =
                    json_output(ctx_from_binary(&temp, &binary).args(["status", "--format=json"]));
                status["semantic"]["status"] == "ready"
                    && status["semantic"]["catch_up"]["sources_completed"]
                        == (INITIAL_SOURCE_COUNT + 2) as u64
                    && status["semantic"]["catch_up"]["sources_total"]
                        == (INITIAL_SOURCE_COUNT + 2) as u64
            },
        );

        let semantic_packet = search_hits(&temp, &binary, explicit_needle, "semantic", "off");
        assert!(
            semantic_packet["results"]
                .as_array()
                .is_some_and(|results| !results.is_empty()),
            "converged semantic index must return the new session: {semantic_packet:#}"
        );
        daemon.assert_running();
    }
}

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
            Arc, Condvar, Mutex,
        },
        thread,
    };

    use super::support::*;

    const SPACE_ID: &str = "fairness-known-answer-space";
    const DIMENSIONS: usize = 4;
    const INITIAL_SOURCE_COUNT: usize = 20;
    const GATE_WAIT_PANIC_TIMEOUT: Duration = Duration::from_secs(60);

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

    struct GateState {
        doc_gate_on_call: Option<usize>,
        pause_next_doc: bool,
        doc_gate_hit: Option<usize>,
        pause_next_query: bool,
        query_gate_hit: bool,
        stopped: bool,
    }

    struct MockSemanticServer {
        endpoint: String,
        stop: Arc<AtomicBool>,
        doc_embed_calls: Arc<AtomicUsize>,
        pace_ms: Arc<AtomicU64>,
        gate: Arc<(Mutex<GateState>, Condvar)>,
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
            let gate = Arc::new((
                Mutex::new(GateState {
                    doc_gate_on_call: Some(gate_on_doc_call),
                    pause_next_doc: false,
                    doc_gate_hit: None,
                    pause_next_query: false,
                    query_gate_hit: false,
                    stopped: false,
                }),
                Condvar::new(),
            ));
            let stop_flag = Arc::clone(&stop);
            let calls_counter = Arc::clone(&doc_embed_calls);
            let pace_counter = Arc::clone(&pace_ms);
            let gate_handle = Arc::clone(&gate);
            let thread = thread::spawn(move || {
                let mut handlers = Vec::new();
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let calls = Arc::clone(&calls_counter);
                            let pace = Arc::clone(&pace_counter);
                            let gate = Arc::clone(&gate_handle);
                            handlers.push(thread::spawn(move || {
                                let _ = handle_http_connection(stream, &calls, &pace, &gate);
                            }));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for handler in handlers {
                    let _ = handler.join();
                }
            });
            Self {
                endpoint: format!("http://{address}"),
                stop,
                doc_embed_calls,
                pace_ms,
                gate,
                thread: Some(thread),
            }
        }

        fn doc_embed_calls(&self) -> usize {
            self.doc_embed_calls.load(Ordering::SeqCst)
        }

        fn set_pace_ms(&self, ms: u64) {
            self.pace_ms.store(ms, Ordering::SeqCst);
        }

        fn wait_for_doc_gate_hit(&self, timeout: Duration) -> usize {
            let (lock, cvar) = &*self.gate;
            let deadline = Instant::now() + timeout;
            let mut state = lock.lock().expect("gate lock");
            while state.doc_gate_hit.is_none() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out after {timeout:?} waiting for document embed gate hit"
                );
                let (next, _) = cvar.wait_timeout(state, remaining).expect("gate wait");
                state = next;
            }
            state.doc_gate_hit.expect("doc gate hit present")
        }

        fn release_doc_gate(&self) {
            let (lock, cvar) = &*self.gate;
            let mut state = lock.lock().expect("gate lock");
            state.doc_gate_on_call = None;
            state.pause_next_doc = false;
            state.doc_gate_hit = None;
            cvar.notify_all();
        }

        fn arm_next_doc_gate(&self) {
            let (lock, cvar) = &*self.gate;
            let mut state = lock.lock().expect("gate lock");
            state.doc_gate_on_call = None;
            state.doc_gate_hit = None;
            state.pause_next_doc = true;
            cvar.notify_all();
        }

        fn arm_next_query_gate(&self) {
            let (lock, cvar) = &*self.gate;
            let mut state = lock.lock().expect("gate lock");
            state.query_gate_hit = false;
            state.pause_next_query = true;
            cvar.notify_all();
        }

        fn wait_for_query_gate_hit(&self, timeout: Duration) {
            let (lock, cvar) = &*self.gate;
            let deadline = Instant::now() + timeout;
            let mut state = lock.lock().expect("gate lock");
            while !state.query_gate_hit {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out after {timeout:?} waiting for query embed gate hit"
                );
                let (next, _) = cvar.wait_timeout(state, remaining).expect("gate wait");
                state = next;
            }
        }

        fn release_query_gate(&self) {
            let (lock, cvar) = &*self.gate;
            let mut state = lock.lock().expect("gate lock");
            state.pause_next_query = false;
            state.query_gate_hit = false;
            cvar.notify_all();
        }
    }

    impl Drop for MockSemanticServer {
        fn drop(&mut self) {
            {
                let (lock, cvar) = &*self.gate;
                let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                state.stopped = true;
                state.doc_gate_on_call = None;
                state.pause_next_doc = false;
                state.pause_next_query = false;
                cvar.notify_all();
            }
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn wait_while_gated(gate: &(Mutex<GateState>, Condvar), is_doc: bool, call_number: usize) {
        let (lock, cvar) = gate;
        let deadline = Instant::now() + GATE_WAIT_PANIC_TIMEOUT;
        let mut state = lock.lock().expect("gate lock");
        if is_doc {
            let should_pause = state.pause_next_doc || state.doc_gate_on_call == Some(call_number);
            if !should_pause || state.stopped {
                return;
            }
            state.doc_gate_hit = Some(call_number);
            cvar.notify_all();
            while (state.pause_next_doc || state.doc_gate_on_call == Some(call_number))
                && !state.stopped
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "mock semantic server doc gate on call #{call_number} was never released within {GATE_WAIT_PANIC_TIMEOUT:?}"
                );
                let (next, _) = cvar.wait_timeout(state, remaining).expect("doc gate wait");
                state = next;
            }
        } else {
            if !state.pause_next_query || state.stopped {
                return;
            }
            state.query_gate_hit = true;
            cvar.notify_all();
            while state.pause_next_query && !state.stopped {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "mock semantic server query gate was never released within {GATE_WAIT_PANIC_TIMEOUT:?}"
                );
                let (next, _) = cvar
                    .wait_timeout(state, remaining)
                    .expect("query gate wait");
                state = next;
            }
        }
    }

    fn handle_http_connection(
        mut stream: TcpStream,
        doc_embed_calls: &AtomicUsize,
        pace_ms: &AtomicU64,
        gate: &(Mutex<GateState>, Condvar),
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
                wait_while_gated(gate, true, call_number);
                let delay = pace_ms.load(Ordering::SeqCst);
                if delay > 0 {
                    thread::sleep(Duration::from_millis(delay));
                }
            } else if input_kind == "query" {
                wait_while_gated(gate, false, 0);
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
        let hit = server.wait_for_doc_gate_hit(Duration::from_secs(20));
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

        // Release the gate with a slow per-batch pace so finishing all 20 sources
        // would take >10 seconds, and assert the explicit Core refresh admits and
        // publishes BEFORE the full semantic re-embed finishes.
        server.set_pace_ms(500);
        server.release_doc_gate();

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

        // Verify the watcher-driven dirty-route path (no explicit `--refresh wait`):
        // with 500ms pacing across 20+ sources, there is ample margin even on a
        // throttled runner for watcher debounce + Core refresh to interleave well
        // before semantic finishes the corpus.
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
            Duration::from_secs(15),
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

        // Verify foreground daemon query preemption (Blocking #2):
        // Hold a real foreground `embed_query` in `query_service` while semantic
        // yields mid-reembed, then release the query and prove semantic wakes up
        // immediately via `wake_daemon_when_idle()` instead of stalling for the
        // 60-second `--loop-interval-seconds` safety timer.
        server.arm_next_doc_gate();
        server.arm_next_query_gate();
        server.set_pace_ms(0);
        let gated_doc_call = server.wait_for_doc_gate_hit(Duration::from_secs(15));
        assert!(
            gated_doc_call < INITIAL_SOURCE_COUNT + 2,
            "expected semantic re-embed to still have remaining sources when testing foreground query preemption (call {gated_doc_call})"
        );

        let query_data_root = data_root(&temp);
        let contract = ctx_daemon_cli::SemanticEmbeddingExecutorConfig::http(
            &server.endpoint,
            ctx_daemon_cli::ExternalSemanticSpace::new(SPACE_ID, DIMENSIONS)
                .expect("valid external semantic space"),
        )
        .expect("valid http semantic config")
        .contract()
        .clone();
        let query_thread = thread::spawn(move || {
            let request = json!({
                "schema_version": ctx_daemon_cli::DAEMON_SEMANTIC_QUERY_SCHEMA_VERSION,
                "op": "embed_query",
                "model_key": contract.model_key(),
                "model_contract_fingerprint": contract.fingerprint(),
                "executor_route_identity": contract.executor_route_identity(),
                "text": "foreground daemon query preemption check",
            });
            ctx_daemon_cli::daemon_query_request(
                &query_data_root,
                request,
                Duration::from_secs(15),
                1024 * 1024,
            )
            .expect("daemon query_service request must succeed")
            .expect("daemon query_service must be reachable")
        });

        server.wait_for_query_gate_hit(Duration::from_secs(15));
        server.release_doc_gate();
        // Give the scheduler time to finish the yielded boundary and park while
        // the foreground query holds DaemonQueryActivity::active_requests == 1.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            server.doc_embed_calls(),
            gated_doc_call,
            "semantic catch-up must stay preempted while a foreground daemon query is active"
        );

        let resume_started = Instant::now();
        server.release_query_gate();
        let query_response = query_thread.join().expect("join foreground query thread");
        assert_eq!(
            query_response["ok"], true,
            "foreground query_service response failed: {query_response:#}"
        );

        // Must resume promptly and converge across all 22 sources well before the
        // 60-second safety reconcile interval.
        wait_for(
            "semantic prompt resume and convergence after foreground query preemption",
            Duration::from_secs(15),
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
        assert!(
            server.doc_embed_calls() > gated_doc_call,
            "semantic must have embedded remaining sources after foreground query finished"
        );
        assert!(
            resume_started.elapsed() < Duration::from_secs(15),
            "semantic resume stalled after foreground query finished: {:?}",
            resume_started.elapsed()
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

use super::*;
use std::sync::{mpsc, Mutex};

struct MixedFixture {
    data_root: PathBuf,
    files: [PathBuf; 2],
    routes: [SourceRouteIdentity; 2],
    replacement: SourceBackedWatchCatalog,
    engine: Arc<CoreRefreshEngine>,
    watch: DaemonWatchRuntime,
    fault: Arc<AtomicUsize>,
    scopes: Arc<Mutex<Vec<SourceBackedRefreshScope>>>,
    roots: Arc<Mutex<Vec<AppliedProviderRoot>>>,
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    block: Arc<std::sync::atomic::AtomicBool>,
    _temp: tempfile::TempDir,
}

impl MixedFixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let data_root = temp.path().join("data");
        let files = [temp.path().join("a.jsonl"), temp.path().join("b.jsonl")];
        for file in &files {
            fs::write(file, b"retained record\n")?;
        }
        let mut registry = SourceBackedProviderRegistry::new();
        let mut routes = Vec::new();
        let mut sources = Vec::new();
        let mut original_roots = Vec::new();
        for (i, file) in files.iter().enumerate() {
            let (provider, source_format) = if i == 0 {
                (CaptureProvider::Codex, "codex_history_jsonl")
            } else {
                (CaptureProvider::Claude, "claude_projects_jsonl_tree")
            };
            let route = SourceBackedRoute::automatic(
                ProviderSource {
                    provider,
                    path: file.clone(),
                    exists: true,
                    source_format,
                    source_kind: ProviderSourceKind::NativeHistory,
                    import_support: ProviderImportSupport::Native,
                    catalog_support: ProviderCatalogSupport::None,
                    status: ProviderSourceStatus::Available,
                    unsupported_reason: None,
                    route_provenance: Default::default(),
                },
                SourceBackedSelectorAuthority::DiscoveredWinner,
                SourceBackedRouteDriver::new(|_| Ok(()), |_| false, |_| true),
            )?;
            let identity = route.metadata().route_identity.clone().unwrap();
            registry.register(route);
            original_roots.push(AppliedProviderRoot::new(
                ProviderRootDefinition {
                    id: format!("root-{i}"),
                    provider,
                    path: file.clone(),
                    group: Some("original".to_owned()),
                    kind: None,
                },
                vec![identity.clone()],
            )?);
            routes.push(identity);
            sources.push(SourceKey::derive(
                if i == 0 { "codex" } else { "claude" },
                source_format,
                format!("session-{i}"),
                1,
                SourceAnchor::CatalogLineage([0x60 + i as u8; 32]),
            )?);
        }
        let mut replacement_registry = registry.clone();
        registry.set_applied_provider_roots(
            true,
            digest(&original_roots),
            original_roots.clone(),
        )?;
        let original = registry.watch_catalog();
        let replacement_roots = original_roots
            .iter()
            .map(|root| {
                let mut definition = root.definition().clone();
                definition.group = Some("replacement".to_owned());
                AppliedProviderRoot::new(definition, root.routes().to_vec())
            })
            .collect::<ctx_history_index::Result<Vec<_>>>()?;
        replacement_registry.set_applied_provider_roots(
            true,
            digest(&replacement_roots),
            replacement_roots,
        )?;
        let replacement = replacement_registry.watch_catalog();
        publish_mixed(
            &source_backed_index_root(&data_root),
            &routes,
            &sources,
            &files,
            &original_roots,
        )?;
        let roots = Arc::new(Mutex::new(original_roots));
        let fault = Arc::new(AtomicUsize::new(3));
        let scopes = Arc::new(Mutex::new(Vec::new()));
        let block = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let executor_roots = Arc::clone(&roots);
        let executor_fault = Arc::clone(&fault);
        let executor_scopes = Arc::clone(&scopes);
        let executor_block = Arc::clone(&block);
        let executor_routes = routes.clone();
        let executor_files = files.clone();
        let executor = Arc::new(move |execution: SourceBackedRefreshExecution<'_>| {
            let scope = execution.admitted_refresh().publication_scope();
            executor_scopes.lock().unwrap().push(scope.clone());
            let roots = executor_roots.lock().unwrap().clone();
            if executor_block.swap(false, Ordering::SeqCst) {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            let selected = match scope {
                SourceBackedRefreshScope::All => executor_routes.iter().cloned().collect(),
                SourceBackedRefreshScope::Exact(routes) => routes,
            };
            let fault = executor_fault.load(Ordering::SeqCst);
            if selected.contains(&executor_routes[0]) && fault == 2 {
                anyhow::bail!("stable internal fixture failure");
            }
            if selected.contains(&executor_routes[0]) && fault == 4 {
                return Err(
                    ctx_history_index::IndexError::CurrentRepublishInsufficientHeadroom {
                        required: 1024,
                        available: 512,
                    }
                    .into(),
                );
            }
            publish_mixed(
                execution.index_root,
                &executor_routes,
                &sources,
                &executor_files,
                &roots,
            )?;
            let pin = Arc::new(VerifiedIndex::open_pinned(execution.index_root)?);
            let current =
                SourceBackedRefreshCurrent::from_sources(&pin.try_manifest().unwrap().sources, 0)?;
            Ok(SourceBackedRefreshPublication {
                generation_id: pin.generation_id().to_owned(),
                published_explicit_source_catalog: execution.explicit_source_catalog.cloned(),
                unsupported_routes: 0,
                certified_source_count: current.source_count,
                certified_source_bytes: current.certified_source_bytes,
                current,
                timings: SourceBackedRefreshTimings::default(),
                route_results: selected
                    .into_iter()
                    .map(|route| {
                        if route == executor_routes[0] && fault < 2 {
                            SourceBackedRefreshRouteResult::failed(
                                route.as_str().to_owned(),
                                if fault == 0 {
                                    "unreadable"
                                } else {
                                    "source_changed"
                                }
                                .to_owned(),
                                true,
                            )
                        } else {
                            SourceBackedRefreshRouteResult::succeeded(
                                route.as_str().to_owned(),
                                true,
                            )
                        }
                    })
                    .collect(),
                zero_source_authority: Vec::new(),
                catalog_route_bindings: Vec::new(),
                verified_index: Some(pin),
            })
        });
        let observations = original.clone();
        let engine = Arc::new(CoreRefreshEngine::with_runtime_for_test(
            executor,
            Arc::new(move |_, _| {
                Ok(observations
                    .route_ids()
                    .map(|route| (route.clone(), observations.certify_route_observation(route)))
                    .collect())
            }),
            Arc::new(crate::paths_status::write_daemon_job_status),
        ));
        engine.install_watch_catalog(original.clone());
        let watch = DaemonWatchRuntime::new(
            Arc::new(DaemonWakeup::default()),
            &crate::test_support::CONFIG,
        );
        watch.catalog.publish(original);
        Ok(Self {
            data_root,
            files,
            routes: routes.try_into().unwrap(),
            replacement,
            engine,
            watch,
            fault,
            scopes,
            roots,
            entered,
            release,
            block,
            _temp: temp,
        })
    }

    fn fail_a(&self, fault: usize) -> Result<serde_json::Value> {
        self.fault.store(fault, Ordering::SeqCst);
        self.engine.schedule_startup_route_reconciliation(
            [self.routes[0].clone()],
            EventWatermark::new(u64::MAX, 1),
            0,
        );
        assert!(self
            .engine
            .enqueue_next_dirty_route(&self.data_root, source_route_ledger_now_ms())?);
        Ok(self.engine.run_next(&self.data_root).unwrap().job)
    }

    fn pending_config(&mut self) {
        self.watch.catalog.publish(self.replacement.clone());
        self.engine.install_watch_catalog(self.replacement.clone());
    }

    fn repair_config(&self) -> Result<()> {
        let mut roots = self.roots.lock().unwrap();
        *roots = roots
            .iter()
            .map(|root| {
                let mut definition = root.definition().clone();
                definition.group = Some("replacement".to_owned());
                AppliedProviderRoot::new(definition, root.routes().to_vec())
            })
            .collect::<ctx_history_index::Result<Vec<_>>>()?;
        Ok(())
    }

    fn wake(&mut self, routes: &[usize], sequence: u64) {
        self.engine.record_watch_routes(
            routes.iter().map(|i| {
                (
                    self.routes[*i].clone(),
                    EventWatermark::new(u64::MAX, sequence),
                )
            }),
            0,
        );
        self.watch.enqueue_pending_provider_root_refresh(
            &self.data_root,
            Some(&self.engine),
            source_route_ledger_now_ms(),
        );
    }

    fn run_scheduled(&self) -> Result<ctx_history_refresh::RefreshRun> {
        self.engine
            .enqueue_next_scheduled_refresh(&self.data_root, source_route_ledger_now_ms())?;
        Ok(self
            .engine
            .run_next(&self.data_root)
            .expect("eligible route work"))
    }
}

fn digest(roots: &[AppliedProviderRoot]) -> String {
    provider_source_config_digest(
        true,
        &roots
            .iter()
            .map(|root| root.definition().clone())
            .collect::<Vec<_>>(),
    )
}

fn publish_mixed(
    index_root: &Path,
    routes: &[SourceRouteIdentity],
    sources: &[SourceKey],
    files: &[PathBuf],
    roots: &[AppliedProviderRoot],
) -> Result<()> {
    let mut writer = GenerationWriter::open(index_root, WriterOptions::default())?
        .into_writer()
        .map_err(crate::committed_generation_recovery_error)?;
    writer.set_applied_provider_roots(true, digest(roots), roots.to_vec())?;
    for (source, file) in sources.iter().zip(files) {
        let bytes = fs::read(file)?;
        writer.begin_source(source.clone())?;
        writer.add_core_record(observation_fixture_record(
            source,
            String::from_utf8(bytes.clone())?,
        ))?;
        writer.certify_source(observation_fixture_certificate(source, &bytes))?;
    }
    let mut snapshots = routes
        .iter()
        .zip(sources)
        .map(|(route, source)| SourceRouteSnapshot::present(route.clone(), vec![source.clone()]))
        .collect::<ctx_history_index::Result<Vec<_>>>()?;
    snapshots.sort_by(|left, right| left.route_identity().cmp(right.route_identity()));
    writer.set_present_source_routes(snapshots)?;
    commit_source_backed_generation_for_test(writer)?;
    Ok(())
}

#[test]
fn pending_root_replacement_blocked_a_stays_idle_while_b_is_due() -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    let failed = fixture.fail_a(0)?;
    assert_eq!(failed["structured_outcome"]["retryable"], false);
    fixture.pending_config();
    for sequence in 2..5 {
        fixture.wake(&[1], sequence);
        let run = fixture.run_scheduled()?;
        assert_eq!(
            run.scope,
            SourceBackedRefreshScope::exact([fixture.routes[1].clone()])
        );
        assert!(!run.failed, "{:#}", run.job);
        assert!(!fixture.engine.has_scheduled_route_work());
        assert_eq!(
            VerifiedIndex::open_pinned(source_backed_index_root(&fixture.data_root))?
                .try_manifest()
                .unwrap()
                .indexed_documents,
            2
        );
    }
    Ok(())
}

#[test]
fn pending_root_replacement_backoff_a_keeps_deadline_while_b_is_due() -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    let failed = fixture.fail_a(1)?;
    assert_eq!(failed["structured_outcome"]["retryable"], true);
    let deadline = fixture
        .engine
        .next_dirty_route_due_at_ms_for_test()
        .unwrap();
    fixture.pending_config();
    fixture.wake(&[1], 2);
    let run = fixture.run_scheduled()?;
    assert_eq!(
        run.scope,
        SourceBackedRefreshScope::exact([fixture.routes[1].clone()])
    );
    assert_eq!(
        fixture.engine.next_dirty_route_due_at_ms_for_test(),
        Some(deadline)
    );
    assert_promoted_retry_backoff(&mut fixture, false)?;
    Ok(())
}

fn assert_promoted_retry_backoff(fixture: &mut MixedFixture, resource_failure: bool) -> Result<()> {
    let first_delay = fixture
        .engine
        .elapse_route_retry_backoff_for_test(&fixture.routes[0])
        .unwrap();
    assert!(
        (8_000..=10_000).contains(&first_delay),
        "first retry delay: {first_delay}"
    );
    fixture.watch.enqueue_pending_provider_root_refresh(
        &fixture.data_root,
        Some(&fixture.engine),
        source_route_ledger_now_ms(),
    );
    let run = fixture.run_scheduled()?;
    assert_eq!(run.scope, SourceBackedRefreshScope::All);
    assert_eq!(run.failed, resource_failure, "{:#}", run.job);
    assert_eq!(run.job["structured_outcome"]["retryable"], true);
    if resource_failure {
        assert_eq!(run.job["error_code"], "resource_unavailable");
    }
    let second_delay = fixture
        .engine
        .elapse_route_retry_backoff_for_test(&fixture.routes[0])
        .unwrap();
    assert!(
        (18_000..=20_000).contains(&second_delay),
        "second retry delay: {second_delay}"
    );
    Ok(())
}

#[test]
fn pending_root_replacement_promoted_resource_retry_keeps_backoff_history() -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    let failed = fixture.fail_a(4)?;
    assert_eq!(failed["error_code"], "resource_unavailable");
    fixture.pending_config();
    assert_promoted_retry_backoff(&mut fixture, true)
}

#[test]
fn pending_root_replacement_paused_a_repair_is_not_starved_by_b() -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    fixture.fail_a(2)?;
    let paused = fixture.fail_a(2)?;
    assert_eq!(paused["automatic_retry"]["state"], "paused");
    fixture.pending_config();
    fs::write(&fixture.files[0], b"repaired record\n")?;
    fixture.repair_config()?;
    fixture.fault.store(3, Ordering::SeqCst);
    fixture.wake(&[0, 1], 2);
    let run = fixture.run_scheduled()?;
    assert_eq!(run.scope, SourceBackedRefreshScope::All);
    assert!(!run.failed, "{:#}", run.job);
    assert_eq!(fixture.scopes.lock().unwrap().len(), 3);
    assert!(!fixture.engine.has_scheduled_route_work());
    let pin = VerifiedIndex::open_pinned(source_backed_index_root(&fixture.data_root))?;
    assert_eq!(
        pin.try_manifest().unwrap().provider_root_config_digest(),
        fixture.replacement.provider_root_config_digest().unwrap()
    );
    Ok(())
}

#[test]
fn pending_root_replacement_exact_b_does_not_consume_paused_a_config_demand() -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    fixture.fail_a(2)?;
    let paused = fixture.fail_a(2)?;
    assert_eq!(paused["automatic_retry"]["state"], "paused");
    fixture.watch.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&fixture.engine),
        WatchCatalogReconcileTrigger::CatalogControl(EventWatermark::new(u64::MAX, 2)),
        false,
        |_| Ok(fixture.replacement.clone()),
        DaemonFileWatcher::start,
    );
    fixture.engine.schedule_startup_route_reconciliation(
        [fixture.routes[1].clone()],
        EventWatermark::new(u64::MAX, 2),
        0,
    );
    fixture.watch.enqueue_pending_provider_root_refresh(
        &fixture.data_root,
        Some(&fixture.engine),
        source_route_ledger_now_ms(),
    );
    let healthy = fixture.run_scheduled()?;
    assert_eq!(
        healthy.scope,
        SourceBackedRefreshScope::exact([fixture.routes[1].clone()])
    );
    assert!(!healthy.failed, "{:#}", healthy.job);
    assert!(fixture.watch.provider_root_refresh_pending_for_test());
    fixture.watch.enqueue_pending_provider_root_refresh(
        &fixture.data_root,
        Some(&fixture.engine),
        source_route_ledger_now_ms(),
    );
    assert!(!fixture.engine.has_pending_request());
    assert!(fixture.watch.provider_root_refresh_pending_for_test());
    assert_eq!(fixture.scopes.lock().unwrap().len(), 3);

    fixture.repair_config()?;
    fs::write(&fixture.files[0], b"repaired record\n")?;
    fixture.fault.store(3, Ordering::SeqCst);
    fixture.wake(&[0], 3);
    let repaired = fixture.run_scheduled()?;
    assert_eq!(repaired.scope, SourceBackedRefreshScope::All);
    assert!(!repaired.failed, "{:#}", repaired.job);
    assert!(!fixture.watch.provider_root_refresh_pending_for_test());
    assert_eq!(fixture.scopes.lock().unwrap().len(), 4);
    let pin = VerifiedIndex::open_pinned(source_backed_index_root(&fixture.data_root))?;
    assert_eq!(
        pin.try_manifest().unwrap().provider_root_config_digest(),
        fixture.replacement.provider_root_config_digest().unwrap()
    );
    Ok(())
}

#[test]
fn pending_root_replacement_config_during_running_request_is_not_consumed() -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    fixture.engine.enqueue_periodic(&fixture.data_root)?;
    fixture.block.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| -> Result<()> {
        let engine = Arc::clone(&fixture.engine);
        let root = fixture.data_root.clone();
        let running = scope.spawn(move || engine.run_next(&root).unwrap());
        fixture.entered.recv_timeout(StdDuration::from_secs(5))?;
        fixture.watch.reconcile_catalog_and_route_authority_with(
            &fixture.data_root,
            Some(&fixture.engine),
            WatchCatalogReconcileTrigger::CatalogControl(EventWatermark::new(u64::MAX, 2)),
            false,
            |_| Ok(fixture.replacement.clone()),
            DaemonFileWatcher::start,
        );
        let pending = fixture.watch.provider_root_refresh_pending_for_test();
        fixture.release.send(())?;
        let run = running.join().unwrap();
        assert!(!run.failed, "{:#}", run.job);
        assert!(
            pending,
            "running predecessor cannot consume a new config demand"
        );
        Ok(())
    })?;
    fixture.repair_config()?;
    fixture.engine.schedule_startup_route_reconciliation(
        fixture.routes.clone(),
        EventWatermark::new(u64::MAX, 2),
        0,
    );
    fixture.watch.enqueue_pending_provider_root_refresh(
        &fixture.data_root,
        Some(&fixture.engine),
        source_route_ledger_now_ms(),
    );
    let run = fixture.run_scheduled()?;
    assert_eq!(run.scope, SourceBackedRefreshScope::All);
    assert!(!run.failed, "{:#}", run.job);
    assert!(!fixture.watch.provider_root_refresh_pending_for_test());
    let pin = VerifiedIndex::open_pinned(source_backed_index_root(&fixture.data_root))?;
    assert_eq!(
        pin.try_manifest().unwrap().provider_root_config_digest(),
        fixture.replacement.provider_root_config_digest().unwrap()
    );
    Ok(())
}

#[test]
fn narrow_selected_routes_refresh_does_not_clear_failed_state_while_automatic_retry_pending(
) -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    let mut runtime = DaemonRuntime::default();
    runtime.config.daemon.mode = crate::config::DaemonMode::SourceRefreshOnly;
    let args = DaemonRunArgs {
        loop_interval_seconds: None,
        max_chunks: None,
        handle_process_signals: false,
        force: false,
        profile: crate::DaemonRunProfile::Persistent,
        start_mode: None,
        trigger_command: None,
        supervisor: crate::DaemonSupervisor::User,
    };
    let run_cycle = |runtime: &mut DaemonRuntime, engine: &CoreRefreshEngine, data_root: &Path| {
        crate::daemon_scheduler::run_daemon_scheduler_cycle_with_activity(
            &args,
            data_root,
            runtime,
            crate::daemon_scheduler::DaemonSchedulerCycleContext {
                deadline: None,
                semantic_enabled: false,
                query_activity: None,
                source_refresh: Some(engine),
                wakeup: None,
            },
            crate::daemon_scheduler::DaemonSchedulerPorts {
                generation_published: &crate::test_support::GENERATION_PUBLISHED,
                semantic: crate::daemon_scheduler::DaemonSemanticJobPorts {
                    artifact_fetcher: &crate::test_support::ARTIFACT,
                    config: &crate::test_support::CONFIG,
                },
                observation: &crate::test_support::OBSERVATION,
            },
        )
    };

    // Route A fails with an internal error, leaving automatic_retry confirming.
    fixture.fault.store(2, Ordering::SeqCst);
    fixture.wake(&[0], 1);
    let failed_iter = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    assert!(failed_iter.failed);
    assert!(!failed_iter.core_refresh_succeeded);
    let mut failed =
        super::super::source_watch::update_daemon_failure_state(false, &failed_iter, false);
    assert!(failed);
    let failed_job = crate::paths_status::read_daemon_job_status(
        &crate::paths_status::daemon_core_refresh_job_path(&fixture.data_root),
    )
    .expect("failed core refresh status");
    assert_eq!(failed_job["automatic_retry"]["state"], "confirming");

    // An unrelated narrow SelectedRoutes refresh on Route B succeeds, but
    // Route A's automatic_retry is still pending so failed state must persist.
    fixture.wake(&[1], 2);
    let narrow_iter = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    assert!(!narrow_iter.failed);
    assert!(!narrow_iter.core_refresh_succeeded);
    assert_eq!(
        fixture.scopes.lock().unwrap().last(),
        Some(&SourceBackedRefreshScope::exact(
            [fixture.routes[1].clone()]
        ))
    );
    failed = super::super::source_watch::update_daemon_failure_state(failed, &narrow_iter, false);
    assert!(
        failed,
        "narrow SelectedRoutes refresh must not clear failed state while automatic_retry is pending"
    );

    // Once Route A is repaired and its retried refresh succeeds, automatic_retry
    // clears and failed state recovers.
    fixture.fault.store(3, Ordering::SeqCst);
    assert!(fixture
        .engine
        .elapse_route_retry_backoff_for_test(&fixture.routes[0])
        .is_some());
    let recovered_iter = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    assert!(!recovered_iter.failed);
    assert!(recovered_iter.core_refresh_succeeded);
    failed =
        super::super::source_watch::update_daemon_failure_state(failed, &recovered_iter, false);
    assert!(
        !failed,
        "failed state must clear once retried routes succeed"
    );
    Ok(())
}

#[test]
fn paused_automatic_retry_does_not_latch_daemon_failed_forever() -> Result<()> {
    let mut fixture = MixedFixture::new()?;
    let mut runtime = DaemonRuntime::default();
    runtime.config.daemon.mode = crate::config::DaemonMode::SourceRefreshOnly;
    let args = DaemonRunArgs {
        loop_interval_seconds: None,
        max_chunks: None,
        handle_process_signals: false,
        force: false,
        profile: crate::DaemonRunProfile::Persistent,
        start_mode: None,
        trigger_command: None,
        supervisor: crate::DaemonSupervisor::User,
    };
    let run_cycle = |runtime: &mut DaemonRuntime, engine: &CoreRefreshEngine, data_root: &Path| {
        crate::daemon_scheduler::run_daemon_scheduler_cycle_with_activity(
            &args,
            data_root,
            runtime,
            crate::daemon_scheduler::DaemonSchedulerCycleContext {
                deadline: None,
                semantic_enabled: false,
                query_activity: None,
                source_refresh: Some(engine),
                wakeup: None,
            },
            crate::daemon_scheduler::DaemonSchedulerPorts {
                generation_published: &crate::test_support::GENERATION_PUBLISHED,
                semantic: crate::daemon_scheduler::DaemonSemanticJobPorts {
                    artifact_fetcher: &crate::test_support::ARTIFACT,
                    config: &crate::test_support::CONFIG,
                },
                observation: &crate::test_support::OBSERVATION,
            },
        )
    };

    // Two identical internal failures pause Route A's automatic retry.
    fixture.fault.store(2, Ordering::SeqCst);
    fixture.wake(&[0], 1);
    let first = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    let mut failed = super::super::source_watch::update_daemon_failure_state(false, &first, false);
    assert!(failed);
    assert!(fixture
        .engine
        .elapse_route_retry_backoff_for_test(&fixture.routes[0])
        .is_some());
    let second = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    failed = super::super::source_watch::update_daemon_failure_state(failed, &second, false);
    assert!(failed);
    let paused_job = crate::paths_status::read_daemon_job_status(
        &crate::paths_status::daemon_core_refresh_job_path(&fixture.data_root),
    )
    .expect("paused core refresh status");
    assert_eq!(paused_job["automatic_retry"]["state"], "paused");
    assert!(
        !fixture.engine.has_pending_failed_route_retries(),
        "a permanently paused route has no active automatic retry pending"
    );

    // A healthy refresh on Route B succeeds and must clear daemon failed state
    // rather than latching forever on the paused checkpoint.
    fixture.wake(&[1], 2);
    let healthy = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    assert!(!healthy.failed);
    assert!(healthy.core_refresh_succeeded);
    failed = super::super::source_watch::update_daemon_failure_state(failed, &healthy, false);
    assert!(
        !failed,
        "paused automatic_retry must not latch daemon failed state forever"
    );
    Ok(())
}

#[test]
fn narrow_refresh_keeps_failed_state_during_resource_unavailable_dirty_route_backoff() -> Result<()>
{
    let mut fixture = MixedFixture::new()?;
    let mut runtime = DaemonRuntime::default();
    runtime.config.daemon.mode = crate::config::DaemonMode::SourceRefreshOnly;
    let args = DaemonRunArgs {
        loop_interval_seconds: None,
        max_chunks: None,
        handle_process_signals: false,
        force: false,
        profile: crate::DaemonRunProfile::Persistent,
        start_mode: None,
        trigger_command: None,
        supervisor: crate::DaemonSupervisor::User,
    };
    let run_cycle = |runtime: &mut DaemonRuntime, engine: &CoreRefreshEngine, data_root: &Path| {
        crate::daemon_scheduler::run_daemon_scheduler_cycle_with_activity(
            &args,
            data_root,
            runtime,
            crate::daemon_scheduler::DaemonSchedulerCycleContext {
                deadline: None,
                semantic_enabled: false,
                query_activity: None,
                source_refresh: Some(engine),
                wakeup: None,
            },
            crate::daemon_scheduler::DaemonSchedulerPorts {
                generation_published: &crate::test_support::GENERATION_PUBLISHED,
                semantic: crate::daemon_scheduler::DaemonSemanticJobPorts {
                    artifact_fetcher: &crate::test_support::ARTIFACT,
                    config: &crate::test_support::CONFIG,
                },
                observation: &crate::test_support::OBSERVATION,
            },
        )
    };

    // Route A fails with ResourceUnavailable: job omits automatic_retry, but
    // dirty_routes holds Route A in active retry backoff.
    fixture.fault.store(4, Ordering::SeqCst);
    fixture.wake(&[0], 1);
    let failed_iter = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    assert!(failed_iter.failed);
    let mut failed =
        super::super::source_watch::update_daemon_failure_state(false, &failed_iter, false);
    assert!(failed);
    let failed_job = crate::paths_status::read_daemon_job_status(
        &crate::paths_status::daemon_core_refresh_job_path(&fixture.data_root),
    )
    .expect("resource-failed core refresh status");
    assert!(
        failed_job.get("automatic_retry").is_none(),
        "resource failures omit automatic_retry: {failed_job:#}"
    );
    assert!(fixture.engine.has_pending_failed_route_retries());

    // An unrelated narrow SelectedRoutes refresh on Route B succeeds, but
    // Route A's dirty-route retry backoff is still pending so failed must persist.
    fixture.wake(&[1], 2);
    let narrow_iter = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    assert!(!narrow_iter.failed);
    assert!(!narrow_iter.core_refresh_succeeded);
    failed = super::super::source_watch::update_daemon_failure_state(failed, &narrow_iter, false);
    assert!(
        failed,
        "unrelated narrow refresh must not clear failed state while ResourceUnavailable route backoff is pending"
    );

    // Once headroom recovers and Route A's retry succeeds, failed clears.
    fixture.fault.store(3, Ordering::SeqCst);
    assert!(fixture
        .engine
        .elapse_route_retry_backoff_for_test(&fixture.routes[0])
        .is_some());
    let recovered_iter = run_cycle(&mut runtime, &fixture.engine, &fixture.data_root)?;
    assert!(!recovered_iter.failed);
    assert!(recovered_iter.core_refresh_succeeded);
    failed =
        super::super::source_watch::update_daemon_failure_state(failed, &recovered_iter, false);
    assert!(
        !failed,
        "failed state must clear once the backed-off ResourceUnavailable route recovers"
    );
    Ok(())
}

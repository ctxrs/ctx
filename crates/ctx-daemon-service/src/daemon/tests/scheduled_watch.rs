use super::*;

#[test]
fn scheduled_catalog_runtime_can_activate_and_stop_the_native_watcher() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data_root = temp.path().join("data");
    let provider_root = temp.path().join("provider");
    let provider_file = provider_root.join("history.jsonl");
    fs::create_dir_all(&data_root)?;
    fs::create_dir_all(&provider_root)?;
    fs::write(&provider_file, b"{\"event\":1}\n")?;
    let catalog = daemon_watch_test_catalog(provider_file);
    let coordinator = CoreRefreshEngine::new();
    let wakeup = Arc::new(DaemonWakeup::default());
    let mut watch_runtime =
        DaemonWatchRuntime::new(Arc::clone(&wakeup), &crate::test_support::CONFIG);

    watch_runtime.reconcile_catalog_and_route_authority_with(
        &data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::ScheduledStartup,
        false,
        |_| Ok(catalog.clone()),
        |_, _, _| -> Result<DaemonFileWatcher> {
            panic!("scheduled startup must not create a native watcher")
        },
    );
    assert!(watch_runtime.file_watcher.is_none());
    assert!(watch_runtime.catalog.snapshot().is_some());
    assert!(coordinator.watch_routes_initialized());
    assert!(
        !coordinator.has_scheduled_route_work(),
        "scheduled startup must not schedule watcherless all-route reconciliation"
    );

    watch_runtime.sync_watcher_policy_with(
        &data_root,
        Some(&coordinator),
        true,
        |_| Ok(catalog.clone()),
        DaemonFileWatcher::start,
    );
    assert!(watch_runtime.file_watcher.is_some());

    watch_runtime.sync_watcher_policy_with(
        &data_root,
        Some(&coordinator),
        false,
        |_| -> Result<SourceBackedWatchCatalog> {
            panic!("stopping the watcher must not rebuild the catalog")
        },
        |_, _, _| -> Result<DaemonFileWatcher> {
            panic!("stopping the watcher must not create a native watcher")
        },
    );
    assert!(watch_runtime.file_watcher.is_none());
    Ok(())
}

#[test]
fn failed_watcher_in_auto_mode_does_not_repeat_all_route_reconciles_per_loop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let fixture = ProviderObservationFixture::new(temp.path())?;
    let coordinator = fixture.restarted_coordinator();
    let wakeup = Arc::new(DaemonWakeup::default());
    let mut watch_runtime = DaemonWatchRuntime::new(wakeup, &crate::test_support::CONFIG);

    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::Startup,
        false,
        |_| Ok(fixture.catalog.clone()),
        |_, _, _| Err(anyhow!("injected startup watcher failure")),
    );
    assert!(watch_runtime.file_watcher.is_none());
    assert!(coordinator.has_scheduled_route_work());

    // Drain the single startup reconciliation boundary.
    coordinator.schedule_startup_route_reconciliation(
        [fixture.route.clone()],
        EventWatermark::new(0, 0),
        0,
    );
    assert!(coordinator.enqueue_next_dirty_route(&fixture.data_root, u64::MAX)?);
    let startup_run = coordinator
        .run_next(&fixture.data_root)
        .expect("startup fallback refresh");
    assert!(!startup_run.failed, "{:#}", startup_run.job);
    assert!(!coordinator.has_scheduled_route_work());

    // Subsequent loop iterations in auto mode must not re-run Startup or
    // re-schedule all routes while waiting for the safety cadence.
    for _ in 0..5 {
        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            true,
            |_| -> Result<SourceBackedWatchCatalog> {
                panic!("auto loop must not retry failed watcher catalog before safety timeout")
            },
            |_, _, _| -> Result<DaemonFileWatcher> {
                panic!("auto loop must not retry failed watcher before safety timeout")
            },
        );
        watch_runtime.reconcile_catalog_and_route_authority_with(
            &fixture.data_root,
            Some(&coordinator),
            WatchCatalogReconcileTrigger::RuntimeActivation,
            false,
            |_| -> Result<SourceBackedWatchCatalog> {
                panic!("runtime activation must not rebuild catalog on every loop")
            },
            |_, _, _| -> Result<DaemonFileWatcher> {
                panic!("runtime activation must not retry watcher on every loop")
            },
        );
        assert!(
            !coordinator.has_scheduled_route_work(),
            "failed watcher must not cause repeated all-route reconciles between safety passes"
        );
    }

    // Safety timeout is the cadence that retries watcher startup and polls routes.
    let watcher_retries = std::cell::Cell::new(0_u64);
    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::SafetyTimeout,
        false,
        |_| Ok(fixture.catalog.clone()),
        |_, _, _| {
            watcher_retries.set(watcher_retries.get() + 1);
            Err(anyhow!("still failing at safety cadence"))
        },
    );
    assert_eq!(watcher_retries.get(), 1);
    assert!(coordinator.has_scheduled_route_work());
    Ok(())
}

#[test]
fn scheduled_mode_1440m_interval_does_no_all_route_reconciliation_between_ticks() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let fixture = ProviderObservationFixture::new(temp.path())?;
    let coordinator = CoreRefreshEngine::with_runtime_for_test(
        Arc::clone(&fixture.executor),
        Arc::new(|_, _| Ok(std::collections::BTreeMap::new())),
        Arc::new(|_, _| Ok(())),
    );
    let wakeup = Arc::new(DaemonWakeup::default());
    let mut watch_runtime = DaemonWatchRuntime::new(wakeup, &crate::test_support::CONFIG);

    // Scheduled startup initializes watch authority without scheduling all routes,
    // leaving ScheduledImport as the sole owner of the one startup exhaustive refresh.
    let startup_missing_scans = watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::ScheduledStartup,
        false,
        |_| Ok(fixture.catalog.clone()),
        |_, _, _| -> Result<DaemonFileWatcher> {
            panic!("scheduled startup must not create a native watcher")
        },
    );
    assert_eq!(startup_missing_scans, 0);
    assert!(watch_runtime.file_watcher.is_none());
    assert!(coordinator.watch_routes_initialized());
    assert!(
        !coordinator.has_scheduled_route_work(),
        "scheduled startup must not duplicate exhaustive route reconciliation"
    );
    assert!(!coordinator.has_pending_request());

    let day = StdDuration::from_secs(1440 * 60);
    let now = Instant::now();
    let now_wall = SystemTime::UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
    let mut schedule = scheduled_import::ScheduledImport::new(now, now_wall, Some(day));

    // Exactly one startup exhaustive SelectedImport is submitted.
    let startup_request = schedule
        .submit_if_due(
            &fixture.data_root,
            Some(day),
            Some(&coordinator),
            now,
            now_wall,
        )
        .expect("scheduled mode submits one startup exhaustive import");
    assert_eq!(
        coordinator
            .status_for_test(&startup_request)
            .and_then(|status| status["reconciliation_demand"].as_str().map(str::to_owned))
            .as_deref(),
        Some("exhaustive")
    );
    let startup_run = coordinator
        .run_next(&fixture.data_root)
        .expect("run startup scheduled import");
    assert!(!startup_run.failed, "{:#}", startup_run.job);
    assert!(!coordinator.has_pending_request());
    assert!(!coordinator.has_scheduled_route_work());

    // Multiple safety passes during the 1440-minute window must not run
    // catalog discovery, mark routes dirty, or enqueue any refresh work.
    for hour in 1..24 {
        let elapsed = StdDuration::from_secs(hour * 3600);
        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            false,
            |_| -> Result<SourceBackedWatchCatalog> {
                panic!("scheduled policy sync must not rebuild catalog")
            },
            |_, _, _| -> Result<DaemonFileWatcher> {
                panic!("scheduled policy sync must not start watcher")
            },
        );
        let safety_missing_scans = watch_runtime.reconcile_catalog_and_route_authority_with(
            &fixture.data_root,
            Some(&coordinator),
            WatchCatalogReconcileTrigger::ScheduledSafetyTimeout,
            false,
            |_| -> Result<SourceBackedWatchCatalog> {
                panic!("healthy scheduled safety pass must not run catalog discovery")
            },
            |_, _, _| -> Result<DaemonFileWatcher> {
                panic!("scheduled safety must not create a native watcher")
            },
        );
        assert_eq!(safety_missing_scans, 0);
        assert!(
            !coordinator.has_scheduled_route_work(),
            "scheduled safety pass at hour {hour} must not mark routes dirty"
        );
        assert_eq!(
            schedule.submit_if_due(
                &fixture.data_root,
                Some(day),
                Some(&coordinator),
                now + elapsed,
                now_wall + elapsed,
            ),
            None,
            "scheduled import must not fire at hour {hour} before 1440m"
        );
        assert!(!coordinator.has_pending_request());
    }

    // Once 1440 minutes elapse, ScheduledImport submits one incremental refresh.
    let next_request = schedule
        .submit_if_due(
            &fixture.data_root,
            Some(day),
            Some(&coordinator),
            now + day,
            now_wall + day,
        )
        .expect("scheduled import must fire once 1440m elapses");
    assert_eq!(
        coordinator
            .status_for_test(&next_request)
            .and_then(|status| status["reconciliation_demand"].as_str().map(str::to_owned))
            .as_deref(),
        Some("incremental")
    );
    assert!(!coordinator.has_scheduled_route_work());
    Ok(())
}

#[test]
fn scheduled_safety_timeout_retries_failed_startup_catalog_then_stops_discovering() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let fixture = ProviderObservationFixture::new(temp.path())?;
    let coordinator = CoreRefreshEngine::new();
    let wakeup = Arc::new(DaemonWakeup::default());
    let mut watch_runtime = DaemonWatchRuntime::new(wakeup, &crate::test_support::CONFIG);

    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::ScheduledStartup,
        false,
        |_| Err(anyhow!("transient startup discovery error")),
        |_, _, _| -> Result<DaemonFileWatcher> {
            panic!("scheduled startup must not create a native watcher")
        },
    );
    assert!(watch_runtime.catalog.snapshot().is_none());

    let retry_calls = std::cell::Cell::new(0_u64);
    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::ScheduledSafetyTimeout,
        false,
        |_| {
            retry_calls.set(retry_calls.get() + 1);
            Ok(fixture.catalog.clone())
        },
        |_, _, _| -> Result<DaemonFileWatcher> {
            panic!("scheduled safety must not create a native watcher")
        },
    );
    assert_eq!(retry_calls.get(), 1);
    assert!(watch_runtime.catalog.snapshot().is_some());
    assert!(coordinator.watch_routes_initialized());
    assert!(!coordinator.has_scheduled_route_work());

    // Once the pending startup catalog succeeds, subsequent safety timeouts
    // must not repeat full provider discovery.
    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::ScheduledSafetyTimeout,
        false,
        |_| -> Result<SourceBackedWatchCatalog> {
            panic!("subsequent scheduled safety passes must not repeat catalog discovery")
        },
        |_, _, _| -> Result<DaemonFileWatcher> {
            panic!("scheduled safety must not create a native watcher")
        },
    );
    Ok(())
}

#[test]
fn degraded_watch_receipt_stays_degraded_across_wakes_and_catalog_errors() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let fixture = ProviderObservationFixture::new(temp.path())?;
    let coordinator = CoreRefreshEngine::new();
    let wakeup = Arc::new(DaemonWakeup::default());
    let mut watch_runtime = DaemonWatchRuntime::new(wakeup, &crate::test_support::CONFIG);

    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::Startup,
        false,
        |_| Err(anyhow!("injected startup catalog failure")),
        DaemonFileWatcher::start,
    );
    assert!(watch_runtime.is_degraded());
    assert_eq!(
        super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root)["status"],
        "degraded"
    );
    let watcher = watch_runtime
        .file_watcher
        .as_ref()
        .expect("watcher starts even without catalog");
    assert!(watcher.is_degraded());
    // Even a direct active-receipt write on a degraded watcher must preserve degraded status.
    watcher.write_receipt("active")?;
    assert_eq!(
        super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root)["status"],
        "degraded"
    );
    assert!(
        !super::super::source_watch::should_write_active_watch_receipt(
            &super::super::super::daemon_wakeup::DaemonWake {
                filesystem: true,
                ..Default::default()
            },
            true,
            false,
            super::super::source_watch::DaemonTimeoutClassification {
                retry_due: false,
                daemon_refresh_due: true,
                scheduled_refresh_due: true,
            },
            watch_runtime.is_degraded(),
        )
    );

    // Recover cleanly on safety timeout.
    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::SafetyTimeout,
        false,
        |_| Ok(fixture.catalog.clone()),
        |_, _, _| panic!("existing watcher must be reused"),
    );
    assert!(!watch_runtime.is_degraded());
    assert_eq!(
        super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root)["status"],
        "active"
    );

    // A later catalog refresh failure while a live watcher has a stale catalog
    // snapshot must not be overwritten by reconcile_roots writing "active".
    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::CatalogControl(EventWatermark::new(2, 1)),
        false,
        |_| Err(anyhow!("injected catalog refresh failure")),
        |_, _, _| panic!("existing watcher must be reused"),
    );
    assert!(watch_runtime.is_degraded());
    let report = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
    assert_eq!(report["status"], "degraded", "{report:#}");
    assert!(
        report["last_error"]
            .as_str()
            .is_some_and(|error| error.contains("injected catalog refresh failure")),
        "{report:#}"
    );

    // An ordinary Filesystem or WatcherRecovery wake does not attempt pending
    // catalog recovery, so reconcile_roots must not overwrite "degraded" with "active".
    for trigger in [
        WatchCatalogReconcileTrigger::Filesystem,
        WatchCatalogReconcileTrigger::WatcherRecovery,
    ] {
        watch_runtime.reconcile_catalog_and_route_authority_with(
            &fixture.data_root,
            Some(&coordinator),
            trigger,
            false,
            |_| panic!("non-catalog wake must not construct catalog"),
            |_, _, _| panic!("existing watcher must be reused"),
        );
        assert!(watch_runtime.is_degraded());
        let after_wake =
            super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
        assert_eq!(
            after_wake["status"], "degraded",
            "ordinary {trigger:?} wake must not overwrite degraded receipt: {after_wake:#}"
        );
        assert!(
            after_wake["last_error"]
                .as_str()
                .is_some_and(|error| error.contains("injected catalog refresh failure")),
            "{after_wake:#}"
        );
    }

    // SafetyTimeout recovers the pending catalog and restores "active".
    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::SafetyTimeout,
        false,
        |_| Ok(fixture.catalog.clone()),
        |_, _, _| panic!("existing watcher must be reused"),
    );
    assert!(!watch_runtime.is_degraded());
    let recovered = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
    assert_eq!(recovered["status"], "active", "{recovered:#}");
    assert!(recovered.get("last_error").is_none(), "{recovered:#}");
    Ok(())
}

#[test]
fn degraded_manifest_error_before_start_watcher_is_not_overwritten_and_recovers() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let fixture = ProviderObservationFixture::new(temp.path())?;
    let owner_root = ctx_daemon_runtime::daemon_root_path(&fixture.data_root);
    ctx_daemon_runtime::create_private_dir_all(&owner_root)?;
    let _lock = ctx_daemon_runtime::PidFileLock::acquire(
        &ctx_daemon_runtime::daemon_lock_path(&fixture.data_root),
        ctx_daemon_runtime::pid_lock_payload(json!({
            "owner_id": "manifest-degraded-owner",
            "started_at_ms": 4242,
        })),
    )?
    .expect("fixture daemon owner");

    let mut registry = SourceBackedProviderRegistry::new();
    registry.register(SourceBackedRoute::automatic(
        ProviderSource {
            provider: CaptureProvider::Codex,
            path: fixture.provider_file.clone(),
            exists: true,
            source_format: "codex_history_jsonl",
            source_kind: ProviderSourceKind::NativeHistory,
            import_support: ProviderImportSupport::Native,
            catalog_support: ProviderCatalogSupport::None,
            status: ProviderSourceStatus::Available,
            unsupported_reason: None,
            route_provenance: Default::default(),
        },
        SourceBackedSelectorAuthority::DiscoveredWinner,
        SourceBackedRouteDriver::new(|_| Ok(()), |_| false, |_| true),
    )?);
    registry.set_applied_provider_roots(true, "a".repeat(64), Vec::new())?;
    let catalog = registry.watch_catalog();

    // Corrupt active generation pointer so pin_published_generation fails during
    // Startup while construct_catalog and start_watcher both succeed.
    let index_root = ctx_history_refresh::source_backed_index_root(&fixture.data_root);
    let pointer_path = index_root.join("active-generation.json");
    let saved_pointer = fs::read(&pointer_path)?;
    fs::write(&pointer_path, b"corrupt-json")?;

    let wakeup = Arc::new(DaemonWakeup::default());
    wakeup.record_cycle(true);
    let mut watch_runtime =
        DaemonWatchRuntime::new(Arc::clone(&wakeup), &crate::test_support::CONFIG);

    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        None,
        WatchCatalogReconcileTrigger::Startup,
        false,
        |_| Ok(catalog.clone()),
        DaemonFileWatcher::start,
    );
    assert!(watch_runtime.file_watcher.is_some());
    assert!(watch_runtime.is_degraded());
    let degraded = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
    assert_eq!(degraded["status"], "degraded", "{degraded:#}");
    assert!(degraded.get("last_error").is_some(), "{degraded:#}");
    assert_eq!(
        degraded["daemon_owner"]["owner_id"],
        "manifest-degraded-owner"
    );
    assert_eq!(degraded["wakeup"]["work_cycles"], 1);

    // Restore valid active generation pointer and let enqueue_pending_provider_root_refresh recover.
    fs::write(&pointer_path, &saved_pointer)?;
    let coordinator = CoreRefreshEngine::new();
    coordinator.install_watch_catalog(catalog);
    watch_runtime.enqueue_pending_provider_root_refresh(
        &fixture.data_root,
        Some(&coordinator),
        source_route_ledger_now_ms(),
    );
    let recovered = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
    assert!(!watch_runtime.is_degraded(), "{recovered:#}");
    assert_eq!(recovered["status"], "active", "{recovered:#}");
    assert!(recovered.get("last_error").is_none(), "{recovered:#}");
    assert_eq!(
        recovered["daemon_owner"]["owner_id"],
        "manifest-degraded-owner"
    );
    assert_eq!(recovered["wakeup"]["work_cycles"], 1);
    Ok(())
}

#[test]
fn scheduled_mode_degraded_receipt_preserves_owner_and_clears_on_recovery() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let fixture = ProviderObservationFixture::new(temp.path())?;
    let owner_root = ctx_daemon_runtime::daemon_root_path(&fixture.data_root);
    ctx_daemon_runtime::create_private_dir_all(&owner_root)?;
    let _lock = ctx_daemon_runtime::PidFileLock::acquire(
        &ctx_daemon_runtime::daemon_lock_path(&fixture.data_root),
        ctx_daemon_runtime::pid_lock_payload(json!({
            "owner_id": "scheduled-owner",
            "started_at_ms": 9876,
        })),
    )?
    .expect("fixture daemon owner");

    let coordinator = CoreRefreshEngine::new();
    let wakeup = Arc::new(DaemonWakeup::default());
    wakeup.record_cycle(true);
    let mut watch_runtime =
        DaemonWatchRuntime::new(Arc::clone(&wakeup), &crate::test_support::CONFIG);

    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::ScheduledStartup,
        false,
        |_| Err(anyhow!("injected scheduled startup error")),
        |_, _, _| panic!("scheduled mode must not create a watcher"),
    );
    assert!(watch_runtime.is_degraded());
    let degraded = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
    assert_eq!(degraded["status"], "degraded", "{degraded:#}");
    assert_eq!(degraded["daemon_owner"]["owner_id"], "scheduled-owner");
    assert_eq!(degraded["wakeup"]["work_cycles"], 1);

    watch_runtime.reconcile_catalog_and_route_authority_with(
        &fixture.data_root,
        Some(&coordinator),
        WatchCatalogReconcileTrigger::ScheduledSafetyTimeout,
        false,
        |_| Ok(fixture.catalog.clone()),
        |_, _, _| panic!("scheduled mode must not create a watcher"),
    );
    assert!(!watch_runtime.is_degraded());
    let recovered = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
    assert_eq!(recovered["status"], "scheduled", "{recovered:#}");
    assert!(recovered.get("last_error").is_none(), "{recovered:#}");
    assert_eq!(recovered["daemon_owner"]["owner_id"], "scheduled-owner");
    assert_eq!(recovered["wakeup"]["work_cycles"], 1);
    Ok(())
}

#[test]
fn live_auto_to_scheduled_transition_preserves_catalog_degradation_and_clears_watcher_only_errors(
) -> Result<()> {
    // 1. Live watcher + unresolved catalog degradation -> switching to scheduled
    // must keep status="degraded" (not clobber to "stopped") until catalog recovers.
    {
        let temp = tempfile::tempdir()?;
        let fixture = ProviderObservationFixture::new(temp.path())?;
        let coordinator = CoreRefreshEngine::new();
        let wakeup = Arc::new(DaemonWakeup::default());
        let mut watch_runtime = DaemonWatchRuntime::new(wakeup, &crate::test_support::CONFIG);

        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            true,
            |_| Err(anyhow!("injected auto catalog failure")),
            DaemonFileWatcher::start,
        );
        assert!(watch_runtime.file_watcher.is_some());
        assert!(watch_runtime.is_degraded());

        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            false,
            |_| panic!("auto->scheduled must not construct catalog"),
            |_, _, _| panic!("auto->scheduled must not start watcher"),
        );
        assert!(watch_runtime.file_watcher.is_none());
        assert!(watch_runtime.is_degraded());
        let still_degraded =
            super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
        assert_eq!(still_degraded["status"], "degraded", "{still_degraded:#}");
        assert!(
            still_degraded["last_error"]
                .as_str()
                .is_some_and(|err| err.contains("injected auto catalog failure")),
            "{still_degraded:#}"
        );

        // Recovering catalog on scheduled safety pass clears degraded -> scheduled.
        watch_runtime.reconcile_catalog_and_route_authority_with(
            &fixture.data_root,
            Some(&coordinator),
            WatchCatalogReconcileTrigger::ScheduledSafetyTimeout,
            false,
            |_| Ok(fixture.catalog.clone()),
            |_, _, _| panic!("scheduled mode must not start watcher"),
        );
        assert!(!watch_runtime.is_degraded());
        let recovered =
            super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
        assert_eq!(recovered["status"], "scheduled", "{recovered:#}");
        assert!(recovered.get("last_error").is_none(), "{recovered:#}");
    }

    // 2. Watcherless watcher_start failure -> switching to scheduled clears
    // degraded immediately to "scheduled" with no last_error.
    {
        let temp = tempfile::tempdir()?;
        let fixture = ProviderObservationFixture::new(temp.path())?;
        let coordinator = CoreRefreshEngine::new();
        let wakeup = Arc::new(DaemonWakeup::default());
        let mut watch_runtime = DaemonWatchRuntime::new(wakeup, &crate::test_support::CONFIG);

        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            true,
            |_| Ok(fixture.catalog.clone()),
            |_, _, _| Err(anyhow!("injected watcher start failure")),
        );
        assert!(watch_runtime.file_watcher.is_none());
        assert!(watch_runtime.is_degraded());
        let degraded = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
        assert_eq!(degraded["status"], "degraded", "{degraded:#}");

        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            false,
            |_| panic!("auto->scheduled must not construct catalog"),
            |_, _, _| panic!("auto->scheduled must not start watcher"),
        );
        assert!(!watch_runtime.is_degraded());
        let cleared = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
        assert_eq!(cleared["status"], "scheduled", "{cleared:#}");
        assert!(cleared.get("last_error").is_none(), "{cleared:#}");
    }

    // 3. Live watcher with cleared missing_routes error -> switching to scheduled
    // writes "stopped" with no stale last_error.
    {
        let temp = tempfile::tempdir()?;
        let fixture = ProviderObservationFixture::new(temp.path())?;
        let coordinator = CoreRefreshEngine::new();
        let wakeup = Arc::new(DaemonWakeup::default());
        let mut watch_runtime = DaemonWatchRuntime::new(wakeup, &crate::test_support::CONFIG);

        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            true,
            |_| Ok(fixture.catalog.clone()),
            DaemonFileWatcher::start,
        );
        assert!(watch_runtime.file_watcher.is_some());
        watch_runtime.set_missing_routes_degraded_for_test(
            &fixture.data_root,
            "injected missing route degradation".to_owned(),
        );
        let degraded = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
        assert_eq!(degraded["status"], "degraded", "{degraded:#}");

        watch_runtime.sync_watcher_policy_with(
            &fixture.data_root,
            Some(&coordinator),
            false,
            |_| panic!("auto->scheduled must not construct catalog"),
            |_, _, _| panic!("auto->scheduled must not start watcher"),
        );
        assert!(!watch_runtime.is_degraded());
        let stopped = super::super::super::daemon_wakeup::daemon_wakeup_report(&fixture.data_root);
        assert_eq!(stopped["status"], "stopped", "{stopped:#}");
        assert!(stopped.get("last_error").is_none(), "{stopped:#}");
    }

    Ok(())
}

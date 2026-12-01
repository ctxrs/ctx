use std::time::Duration;

use serde_json::Value;

use super::*;

const DISABLED_INDEXING_MODE_FILE: &str = "disabled-indexing-mode.json";
const LIFECYCLE_WAKEUP_TIMEOUT: Duration = Duration::from_millis(500);
const LIFECYCLE_WAKEUP_RESPONSE_MAX_BYTES: u64 = 16 * 1024;

pub fn run_daemon_command(
    args: DaemonArgs,
    data_root: PathBuf,
    config: &DaemonRuntimeConfig,
    ui: &mut Ui,
) -> Result<()> {
    match args.command {
        DaemonCommand::Run(args) => super::super::daemon_supervisor::with_daemon_run_application(
            config,
            false,
            |application| run_daemon(application, args, data_root, ui),
        ),
        DaemonCommand::Status(args) => {
            super::super::daemon_supervisor::with_daemon_run_application(
                config,
                false,
                |application| {
                    let started = Instant::now();
                    let telemetry_root = data_root.clone();
                    let result = run_daemon_status(application, args, data_root, ui);
                    application.observe_daemon_operation(
                        &telemetry_root,
                        ctx_daemon_application::DaemonObservedOperation::Status,
                        result.is_ok(),
                        started.elapsed(),
                    );
                    result
                },
            )
        }
        DaemonCommand::Enable(args) => {
            let target_mode = resolve_daemon_enable_mode(&data_root)?;
            super::super::daemon_supervisor::with_daemon_run_application_for_mode(
                config,
                target_mode,
                |application| {
                    let started = Instant::now();
                    let telemetry_root = data_root.clone();
                    let result = run_daemon_enabled_update(application, args, data_root, true, ui);
                    if result.is_ok() {
                        clear_disabled_indexing_mode(&telemetry_root);
                    }
                    application.observe_daemon_operation(
                        &telemetry_root,
                        ctx_daemon_application::DaemonObservedOperation::Enable,
                        result.is_ok(),
                        started.elapsed(),
                    );
                    result
                },
            )
        }
        DaemonCommand::Disable(args) => {
            let previous = if args.prepare_uninstall {
                None
            } else {
                Some(ctx_app_config::persisted_indexing_mode(&data_root)?)
            };
            let rollback_mode = previous
                .filter(|mode| mode.runs_daemon())
                .unwrap_or(ctx_app_config::IndexingMode::Automatic);
            super::super::daemon_supervisor::with_daemon_run_application_for_mode(
                config,
                rollback_mode,
                |application| {
                    let started = Instant::now();
                    let telemetry_root = data_root.clone();
                    let result = run_daemon_disable(application, args, data_root, ui);
                    if result.is_ok() {
                        if let Some(previous) = previous.filter(|mode| mode.runs_daemon()) {
                            record_disabled_indexing_mode(&telemetry_root, previous);
                        }
                    }
                    application.observe_daemon_operation(
                        &telemetry_root,
                        ctx_daemon_application::DaemonObservedOperation::Disable,
                        result.is_ok(),
                        started.elapsed(),
                    );
                    result
                },
            )
        }
    }
}

pub(super) fn run_daemon_status(
    application: &ctx_daemon_application::DaemonApplication<'_>,
    args: FormatArgs,
    data_root: PathBuf,
    ui: &mut Ui,
) -> Result<()> {
    let daemon =
        super::super::paths_status::daemon_report_with_application(application, &data_root, true);
    if args.format.is_json() {
        print_json(json!({
            "schema_version": 2,
            "daemon": daemon,
        }))?;
    } else {
        let document =
            render_daemon_status_human(ui.stdout_context(), DaemonStatusView::daemon_only(&daemon));
        ui.write_stdout(&document)?;
    }
    Ok(())
}

pub(super) fn run_daemon_enabled_update(
    application: &ctx_daemon_application::DaemonApplication<'_>,
    args: FormatArgs,
    data_root: PathBuf,
    enabled: bool,
    ui: &mut Ui,
) -> Result<()> {
    let update = apply_indexing_mode(application, &data_root, enabled)?;
    let effective_enabled = update.automatic;
    let supervisor = update.supervisor;
    let persistent = update.persistent;
    let running = update.running;
    let pid = update.pid;
    let config_path = data_root.join(CONFIG_FILE);
    if args.format.is_json() {
        print_json(json!({
            "schema_version": 2,
            "daemon_enabled": effective_enabled,
            "running": running,
            "pid": pid,
            "persistent": persistent,
            "supervisor": supervisor,
            "config_path": config_path,
        }))?;
    } else if effective_enabled {
        let document = render_daemon_enable_receipt(
            ui.stdout_context(),
            running,
            persistent,
            &supervisor,
            &config_path,
        );
        ui.write_stdout(&document)?;
    } else {
        let document =
            render_daemon_disable_receipt(ui.stdout_context(), &supervisor, &config_path);
        ui.write_stdout(&document)?;
    }
    Ok(())
}

pub fn update_indexing_mode(
    data_root: &Path,
    config: &DaemonRuntimeConfig,
    mode: ctx_app_config::IndexingMode,
    interval_minutes: Option<u64>,
) -> Result<crate::IndexingModeUpdate> {
    use super::super::daemon_supervisor::with_daemon_run_application_for_mode;
    let mut previous_mode = None;
    let update = with_daemon_run_application_for_mode(
        config,
        mode,
        |application| -> Result<crate::IndexingModeUpdate> {
            let update = application
                .update_daemon_indexing_mode(
                    data_root,
                    mode.runs_daemon(),
                    || ctx_app_config::persisted_indexing_policy(data_root),
                    |&(prev_mode, _prev_interval)| {
                        previous_mode = Some(prev_mode);
                        ctx_app_config::set_indexing_mode_and_interval_minutes(
                            data_root,
                            mode,
                            interval_minutes,
                        )?;
                        Ok(prev_mode.runs_daemon() && mode.runs_daemon() && prev_mode != mode)
                    },
                    |&(prev_mode, prev_interval)| {
                        ctx_app_config::restore_indexing_policy(data_root, prev_mode, prev_interval)
                    },
                )
                .map_err(daemon_enabled_update_error)?;
            Ok(crate::IndexingModeUpdate {
                automatic: update.enabled,
                running: update.running,
                pid: update.pid,
                persistent: update.persistent,
                supervisor: update.supervisor.into_json(),
            })
        },
    )?;
    if mode.runs_daemon() {
        clear_disabled_indexing_mode(data_root);
        if previous_mode == Some(ctx_app_config::IndexingMode::Scheduled)
            && mode == ctx_app_config::IndexingMode::Scheduled
        {
            // Wake a running scheduled daemon so an updated interval takes
            // effect immediately rather than waiting for the previous deadline.
            let _ = ctx_daemon_service::daemon_source_refresh_request(
                data_root,
                crate::compact_json(json!({
                    "schema_version": 1,
                    "op": "lifecycle_wakeup",
                })),
                LIFECYCLE_WAKEUP_TIMEOUT,
                LIFECYCLE_WAKEUP_RESPONSE_MAX_BYTES,
            );
        }
    } else if let Some(previous) = previous_mode.filter(|prev| prev.runs_daemon()) {
        record_disabled_indexing_mode(data_root, previous);
    }
    Ok(update)
}

fn disabled_indexing_mode_path(data_root: &Path) -> PathBuf {
    data_root.join("daemon").join(DISABLED_INDEXING_MODE_FILE)
}

fn record_disabled_indexing_mode(data_root: &Path, previous: ctx_app_config::IndexingMode) {
    if !previous.runs_daemon() {
        return;
    }
    let _ = ctx_daemon_runtime::write_private_json_file(
        &disabled_indexing_mode_path(data_root),
        &json!({
            "schema_version": 1,
            "mode": previous.as_str(),
        }),
    );
}

fn read_disabled_indexing_mode(data_root: &Path) -> Option<ctx_app_config::IndexingMode> {
    let text = std::fs::read_to_string(disabled_indexing_mode_path(data_root)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    match value.get("mode").and_then(Value::as_str)? {
        "auto" => Some(ctx_app_config::IndexingMode::Automatic),
        "scheduled" => Some(ctx_app_config::IndexingMode::Scheduled),
        _ => None,
    }
}

fn clear_disabled_indexing_mode(data_root: &Path) {
    let _ = std::fs::remove_file(disabled_indexing_mode_path(data_root));
}

fn resolve_daemon_enable_mode(data_root: &Path) -> Result<ctx_app_config::IndexingMode> {
    let current = ctx_app_config::persisted_indexing_mode(data_root)?;
    if current.runs_daemon() {
        return Ok(current);
    }
    Ok(read_disabled_indexing_mode(data_root).unwrap_or(ctx_app_config::IndexingMode::Automatic))
}

fn apply_indexing_mode(
    application: &ctx_daemon_application::DaemonApplication<'_>,
    data_root: &Path,
    automatic: bool,
) -> Result<crate::IndexingModeUpdate> {
    let update = application
        .update_daemon_enabled(data_root, automatic)
        .map_err(daemon_enabled_update_error)?;
    Ok(crate::IndexingModeUpdate {
        automatic: update.enabled,
        running: update.running,
        pid: update.pid,
        persistent: update.persistent,
        supervisor: update.supervisor.into_json(),
    })
}

fn daemon_enabled_update_error(
    error: ctx_daemon_application::DaemonEnabledUpdateError,
) -> anyhow::Error {
    match error {
        ctx_daemon_application::DaemonEnabledUpdateError::Operation(error) => error,
        ctx_daemon_application::DaemonEnabledUpdateError::StartSuppressed => anyhow!(
            "ctx daemon start was suppressed (hosted_uninstall_active); retry after it clears or run `ctx setup --no-daemon`"
        ),
        ctx_daemon_application::DaemonEnabledUpdateError::Supervisor(error) => {
            error.context("establish ctx daemon supervision")
        }
        ctx_daemon_application::DaemonEnabledUpdateError::Start(error) => match error {
            ctx_daemon_application::DaemonStartError::Suppressed(reason) => anyhow!(
                "ctx daemon start was suppressed ({reason}); retry after it clears or run `ctx setup --no-daemon`"
            ),
            ctx_daemon_application::DaemonStartError::BinaryIdentity(error) => error,
            ctx_daemon_application::DaemonStartError::Start(error) => anyhow!(
                "ctx daemon did not start: {error:#}. Run `ctx status --format json`, then `ctx daemon run` for details"
            ),
            ctx_daemon_application::DaemonStartError::Ready(error) => anyhow!(
                "ctx daemon did not become ready: {error}. Run `ctx status --format json`, then `ctx daemon run` for details"
            ),
        },
    }
}

fn run_daemon_disable(
    application: &ctx_daemon_application::DaemonApplication<'_>,
    args: DaemonDisableArgs,
    data_root: PathBuf,
    ui: &mut Ui,
) -> Result<()> {
    if !args.prepare_uninstall {
        return run_daemon_enabled_update(
            application,
            FormatArgs {
                format: args.format,
            },
            data_root,
            false,
            ui,
        );
    }
    let report = super::super::daemon_autostart::prepare_daemon_uninstall(&data_root)?;
    if args.format.is_json() {
        print_json(report)?;
    } else {
        let document = render_daemon_prepare_uninstall_receipt(ui.stdout_context(), &report);
        ui.write_stdout(&document)?;
    }
    Ok(())
}

pub(crate) fn remove_released_daemon_service_artifacts(data_root: &Path) -> Result<()> {
    let endpoint_paths = [
        ctx_daemon_service::DaemonIpcService::SemanticQuery,
        ctx_daemon_service::DaemonIpcService::SourceRefresh,
    ]
    .map(|service| ctx_daemon_service::daemon_service_endpoint_path(data_root, service));
    ctx_daemon_runtime::remove_released_daemon_service_endpoints(data_root, &endpoint_paths)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ctx_app_config::IndexingMode;
    use ctx_daemon_application::{
        DaemonApplication, DaemonApplicationHost, DaemonConfigSnapshot, DaemonEndpointObservation,
        DaemonHostRunRequest, DaemonMode, DaemonTrigger,
    };

    use super::*;

    struct FailingSwitchHost {
        config_calls: AtomicUsize,
        hosted_uninstall: bool,
        on_shutdown: Option<Box<dyn Fn(&Path) + Send + Sync>>,
    }

    impl FailingSwitchHost {
        fn new() -> Self {
            Self {
                config_calls: AtomicUsize::new(0),
                hosted_uninstall: false,
                on_shutdown: None,
            }
        }

        fn with_hosted_uninstall() -> Self {
            Self {
                config_calls: AtomicUsize::new(0),
                hosted_uninstall: true,
                on_shutdown: None,
            }
        }

        fn with_on_shutdown(callback: impl Fn(&Path) + Send + Sync + 'static) -> Self {
            Self {
                config_calls: AtomicUsize::new(0),
                hosted_uninstall: false,
                on_shutdown: Some(Box::new(callback)),
            }
        }
    }

    impl DaemonApplicationHost for FailingSwitchHost {
        fn persistent_daemon_spawned(&self, _data_root: &Path) {}
        fn hosted_uninstall_active(&self) -> Result<bool> {
            Ok(self.hosted_uninstall)
        }
        fn hosted_uninstall_active_for_executable(&self, _executable: &Path) -> Result<bool> {
            Ok(false)
        }
        fn managed_install_executable(&self) -> Result<Option<PathBuf>> {
            Ok(None)
        }
        fn installation_upgrade_active(&self) -> Result<bool> {
            Ok(false)
        }
        fn automatic_upgrade_recovery_allowed(&self, _data_root: &Path) -> Result<bool> {
            Ok(false)
        }
        fn daemon_config(&self, data_root: &Path) -> Result<DaemonConfigSnapshot> {
            let call = self.config_calls.fetch_add(1, Ordering::SeqCst);
            let mode = ctx_app_config::persisted_indexing_mode(data_root)?;
            if call == 0 {
                // Inject a failure during the requested switch to scheduled mode.
                anyhow::bail!("injected scheduled startup failure");
            }
            Ok(DaemonConfigSnapshot {
                enabled: mode.runs_daemon(),
                mode: DaemonMode::Full,
                semantic_enabled: false,
                semantic_executor: "builtin".to_owned(),
                semantic_contract_fingerprint: "test".to_owned(),
                semantic_builtin_throttling_configured: true,
                semantic_builtin_throttling_effective: Some(true),
            })
        }
        fn observe_daemon_config(&self, data_root: &Path) -> Result<DaemonConfigSnapshot> {
            self.daemon_config(data_root)
        }
        fn persisted_daemon_enabled(&self, data_root: &Path) -> Result<bool> {
            ctx_app_config::persisted_daemon_enabled(data_root)
        }
        fn defer_restart_for_upgrade_handoff(
            &self,
            _data_root: &Path,
            _trigger: DaemonTrigger,
        ) -> Result<Option<ctx_daemon_runtime::DaemonHandoffRestartDeferral>> {
            Ok(None)
        }
        fn request_lifecycle_wakeup(
            &self,
            _data_root: &Path,
            _request: Value,
            _timeout: Duration,
            _response_limit: u64,
        ) -> Result<Option<Value>> {
            Ok(None)
        }
        fn home_dir(&self) -> Option<PathBuf> {
            std::env::var_os("HOME").map(PathBuf::from)
        }
        fn run_daemon_service(
            &self,
            _data_root: &Path,
            _request: DaemonHostRunRequest,
        ) -> Result<()> {
            Ok(())
        }
        fn set_daemon_enabled(&self, data_root: &Path, enabled: bool) -> Result<()> {
            ctx_app_config::set_daemon_enabled(data_root, enabled)
        }
        fn request_daemon_shutdown(
            &self,
            data_root: &Path,
            _timeout: Duration,
            _response_limit: u64,
        ) -> Result<()> {
            if let Some(callback) = &self.on_shutdown {
                callback(data_root);
            }
            Ok(())
        }
        fn terminate_current_executable_daemon(&self, _data_root: &Path) -> Result<()> {
            Ok(())
        }
        fn remove_released_daemon_service_artifacts(&self, _data_root: &Path) -> Result<()> {
            Ok(())
        }
        fn cancel_core_finalization_generation_lease(
            &self,
            _data_root: &Path,
            _reason: &str,
        ) -> Result<()> {
            Ok(())
        }
        fn observe_source_refresh_endpoint(
            &self,
            _identity_path: &Path,
        ) -> DaemonEndpointObservation {
            DaemonEndpointObservation {
                available: false,
                transport: None,
                owner_pid: None,
                address: None,
            }
        }
        fn deliver_daemon_events(
            &self,
            _data_root: &Path,
            _events: &[ctx_client_observability::analytics::PublicEventV1],
        ) {
        }
    }

    #[test]
    fn failed_auto_to_scheduled_switch_rolls_back_mode_and_interval_and_disables_supervisor_first() {
        use std::sync::{
            atomic::AtomicBool,
            Arc,
        };

        let temp = tempfile::tempdir().unwrap();
        let data_root = temp.path().to_path_buf();
        ctx_app_config::set_indexing_mode(&data_root, IndexingMode::Automatic).unwrap();
        assert_eq!(
            ctx_app_config::persisted_indexing_policy(&data_root).unwrap(),
            (IndexingMode::Automatic, None)
        );

        // Hold the real daemon lock in a helper thread until shutdown is
        // requested so `request_daemon_shutdown` actually executes during the
        // switch and can assert the supervisor receipt is already disabled.
        let lock_acquired = Arc::new(AtomicBool::new(false));
        let release_lock = Arc::new(AtomicBool::new(false));
        let supervisor_disabled_before_shutdown = Arc::new(AtomicBool::new(false));
        let lock_thread = {
            let data_root = data_root.clone();
            let lock_acquired = Arc::clone(&lock_acquired);
            let release_lock = Arc::clone(&release_lock);
            std::thread::spawn(move || {
                let _lock = ctx_daemon_runtime::DaemonLock::acquire(&data_root).unwrap();
                lock_acquired.store(true, Ordering::SeqCst);
                while !release_lock.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        while !lock_acquired.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }

        let host = FailingSwitchHost::with_on_shutdown({
            let release_lock = Arc::clone(&release_lock);
            let supervisor_disabled_before_shutdown =
                Arc::clone(&supervisor_disabled_before_shutdown);
            move |root| {
                let receipt = std::fs::read_to_string(root.join("daemon/supervisor.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok());
                if receipt
                    .as_ref()
                    .and_then(|value| value.get("status"))
                    .and_then(Value::as_str)
                    == Some("disabled")
                {
                    supervisor_disabled_before_shutdown.store(true, Ordering::SeqCst);
                }
                release_lock.store(true, Ordering::SeqCst);
            }
        });
        let application = DaemonApplication::new(&host);

        let err = application
            .update_daemon_indexing_mode(
                &data_root,
                true,
                || ctx_app_config::persisted_indexing_policy(&data_root),
                |&(prev_mode, _)| {
                    ctx_app_config::set_indexing_mode_and_interval_minutes(
                        &data_root,
                        IndexingMode::Scheduled,
                        Some(60),
                    )?;
                    Ok(prev_mode.runs_daemon() && prev_mode != IndexingMode::Scheduled)
                },
                |&(prev_mode, prev_interval)| {
                    ctx_app_config::restore_indexing_policy(&data_root, prev_mode, prev_interval)
                },
            )
            .unwrap_err();
        release_lock.store(true, Ordering::SeqCst);
        lock_thread.join().unwrap();

        let message = format!("{:?}", err);
        assert!(
            message.contains("injected scheduled startup failure"),
            "{message}"
        );
        assert!(
            supervisor_disabled_before_shutdown.load(Ordering::SeqCst),
            "mode switch must disable the OS supervisor before requesting daemon shutdown"
        );
        assert_eq!(
            ctx_app_config::persisted_indexing_policy(&data_root).unwrap(),
            (IndexingMode::Automatic, None),
            "failed switch must roll back both mode and unset interval_minutes"
        );

        // Also verify rollback when a prior interval_minutes was present.
        ctx_app_config::set_indexing_interval_minutes(&data_root, 15).unwrap();
        let host = FailingSwitchHost::new();
        let application = DaemonApplication::new(&host);
        let _ = application
            .update_daemon_indexing_mode(
                &data_root,
                true,
                || ctx_app_config::persisted_indexing_policy(&data_root),
                |&(prev_mode, _)| {
                    ctx_app_config::set_indexing_mode_and_interval_minutes(
                        &data_root,
                        IndexingMode::Scheduled,
                        Some(120),
                    )?;
                    Ok(prev_mode.runs_daemon() && prev_mode != IndexingMode::Scheduled)
                },
                |&(prev_mode, prev_interval)| {
                    ctx_app_config::restore_indexing_policy(&data_root, prev_mode, prev_interval)
                },
            )
            .unwrap_err();
        assert_eq!(
            ctx_app_config::persisted_indexing_policy(&data_root).unwrap(),
            (IndexingMode::Automatic, Some(15)),
            "failed switch must restore prior interval_minutes"
        );
    }

    #[test]
    fn hosted_uninstall_rejects_indexing_mode_update_without_mutating_interval_minutes() {
        let temp = tempfile::tempdir().unwrap();
        let data_root = temp.path();
        ctx_app_config::set_indexing_mode(data_root, IndexingMode::Manual).unwrap();
        let host = FailingSwitchHost::with_hosted_uninstall();
        let application = DaemonApplication::new(&host);

        let err = application
            .update_daemon_indexing_mode(
                data_root,
                true,
                || ctx_app_config::persisted_indexing_policy(data_root),
                |&(prev_mode, _)| {
                    ctx_app_config::set_indexing_mode_and_interval_minutes(
                        data_root,
                        IndexingMode::Scheduled,
                        Some(30),
                    )?;
                    Ok(prev_mode.runs_daemon() && prev_mode != IndexingMode::Scheduled)
                },
                |&(prev_mode, prev_interval)| {
                    ctx_app_config::restore_indexing_policy(data_root, prev_mode, prev_interval)
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            ctx_daemon_application::DaemonEnabledUpdateError::StartSuppressed
        ));
        assert_eq!(
            ctx_app_config::persisted_indexing_policy(data_root).unwrap(),
            (IndexingMode::Manual, None),
            "hosted uninstall fence must reject before persisting interval_minutes"
        );
    }

    #[test]
    fn daemon_enable_after_disable_restores_previously_configured_scheduled_mode() {
        let temp = tempfile::tempdir().unwrap();
        let data_root = temp.path();

        // Configured as scheduled with custom interval.
        ctx_app_config::set_indexing_mode(data_root, IndexingMode::Scheduled).unwrap();
        ctx_app_config::set_indexing_interval_minutes(data_root, 15).unwrap();
        assert_eq!(
            resolve_daemon_enable_mode(data_root).unwrap(),
            IndexingMode::Scheduled,
            "enable while already scheduled must keep scheduled"
        );

        // Simulate disable: record previous mode and persist manual.
        let previous = ctx_app_config::persisted_indexing_mode(data_root).unwrap();
        ctx_app_config::set_indexing_mode(data_root, IndexingMode::Manual).unwrap();
        record_disabled_indexing_mode(data_root, previous);
        assert_eq!(
            resolve_daemon_enable_mode(data_root).unwrap(),
            IndexingMode::Scheduled
        );

        // Repeated disable while already manual must not overwrite the remembered mode.
        let second_previous = ctx_app_config::persisted_indexing_mode(data_root).unwrap();
        record_disabled_indexing_mode(data_root, second_previous);
        assert_eq!(
            resolve_daemon_enable_mode(data_root).unwrap(),
            IndexingMode::Scheduled
        );

        // Re-enable restores scheduled and keeps the configured interval_minutes.
        let restored = resolve_daemon_enable_mode(data_root).unwrap();
        ctx_app_config::set_indexing_mode(data_root, restored).unwrap();
        clear_disabled_indexing_mode(data_root);
        let config = ctx_app_config::AppConfig::load(data_root).unwrap();
        assert_eq!(config.indexing.mode, IndexingMode::Scheduled);
        assert_eq!(config.indexing.interval_minutes, Some(15));

        // Fresh manual config with no remembered mode defaults to auto.
        ctx_app_config::set_indexing_mode(data_root, IndexingMode::Manual).unwrap();
        assert_eq!(
            resolve_daemon_enable_mode(data_root).unwrap(),
            IndexingMode::Automatic
        );
    }
}

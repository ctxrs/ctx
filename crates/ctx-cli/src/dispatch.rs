use std::{env, io, path::PathBuf, process::ExitCode, time::Instant};

use anyhow::{Context, Result};
use clap::CommandFactory as _;
use ctx_history_platform::default_data_root;

use crate::{
    analytics::{
        self, count_bucket, ClientOperationDraft, DocsTelemetry, DoctorTelemetry, IndexTelemetry,
        IntegrationTelemetry, LocateTelemetry, SearchTelemetry, SetupTelemetry, ShowTelemetry,
        SourcesTelemetry, StatusTelemetry, TargetKind, UpgradeMode, UpgradeOperation,
        UpgradeTelemetry,
    },
    cli::{CommandRoot, DaemonCommand, DaemonTriggerCommandArg, ImportArgs},
    commands::{
        doctor::run_doctor_with_components as run_doctor,
        import::{run_import, ProviderRefreshCollector},
        index::run_index,
        list::run_list,
        locate::run_locate,
        search::{run_search, CliRefreshArg},
        semantic::run_semantic,
        setup::run_setup,
        show::{run_show, ShowArgs, ShowTarget},
        sources::run_sources,
        stats::{malformed_config_failure as malformed_stats_config_failure, run as run_stats},
        status::{
            malformed_config_failure_with_components as malformed_config_failure,
            removed_cloud_config_failure_with_components as removed_cloud_config_failure,
            run_status_authorized_with_components as run_status, run_usage_action,
        },
    },
    docs, integrations, local_usage, mcp,
    operation_descriptor::{CliOperation, OperationDescriptor},
    output::{OutputFormat, OutputMeasurement},
    presentation_limit, semantic,
    ui::{
        diagnostic, outcome, scan_color_mode, scan_machine_output_hint, ColorMode, Diagnostic,
        DiagnosticLevel, Outcome, OutcomeState, Ui,
    },
    upgrade,
};
use ctx_app_config::{AppConfig, DeprecatedControls};

mod classification;
#[cfg(test)]
use classification::command_local_usage_draft;
use classification::{
    command_can_report_malformed_config, command_daemon_autostart_trigger,
    command_is_status_report, command_json_output, command_machine_readable_output, quiet_output,
};
pub(crate) use classification::{
    command_deprecation_warning_eligible, command_operation_descriptor,
};
mod finalization;
mod parse;
mod semantic_completion_error;
#[cfg(test)]
mod test_support;

use finalization::{
    complete_local_usage, flush_cli_output, record_analytics_after_output,
    record_search_final_delivery,
};
use parse::parse_cli_from;

#[derive(Debug, thiserror::Error)]
#[error("JSON error was already rendered")]
struct RenderedJsonError;

#[derive(Debug, thiserror::Error)]
#[error("CLI parser output was already rendered")]
struct RenderedClapError(u8);

#[derive(Debug, thiserror::Error)]
#[error("independent command completed")]
struct EngineExit(i32);

pub(crate) use ctx_history_cli::RenderedCliError;

pub(crate) fn rendered_cli_error() -> anyhow::Error {
    RenderedCliError.into()
}

pub(crate) fn run() -> ExitCode {
    #[cfg(test)]
    if let Some(exit_code) = run_index_dashboard_fixture_if_requested() {
        return exit_code;
    }

    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.is::<EngineExit>() => {
            std::process::exit(error.downcast_ref::<EngineExit>().map_or(1, |exit| exit.0));
        }
        Err(error) if ctx_daemon_cli::finite_worker_interrupted(&error) => ExitCode::from(130),
        Err(error)
            if error
                .downcast_ref::<finalization::FinalOutputFlushError>()
                .is_some_and(finalization::FinalOutputFlushError::is_broken_pipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(error) if error.is::<RenderedClapError>() => {
            let exit_code = error
                .downcast_ref::<RenderedClapError>()
                .map_or(2, |rendered| rendered.0);
            ExitCode::from(exit_code)
        }
        Err(error) if error.is::<RenderedJsonError>() || error.is::<RenderedCliError>() => {
            ExitCode::FAILURE
        }
        Err(error) => {
            if render_unhandled_command_error(&error).is_err() {
                eprintln!("Error: {error:?}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
fn run_index_dashboard_fixture_if_requested() -> Option<ExitCode> {
    use std::ffi::{OsStr, OsString};

    use clap::Parser as _;

    let mut process_args = env::args_os();
    let _program = process_args.next();
    if process_args.next().as_deref()
        != Some(OsStr::new(
            crate::commands::index::dashboard_fixture::COMMAND_NAME,
        ))
    {
        return None;
    }

    let fixture_args = std::iter::once(OsString::from(
        crate::commands::index::dashboard_fixture::COMMAND_NAME,
    ))
    .chain(process_args);
    let args = match crate::cli::IndexDashboardFixtureArgs::try_parse_from(fixture_args) {
        Ok(args) => args,
        Err(error) => {
            let exit_code = u8::try_from(error.exit_code()).unwrap_or(2);
            let _ = error.print();
            return Some(ExitCode::from(exit_code));
        }
    };
    let mut ui = Ui::stdio(args.color.into());
    let result =
        crate::commands::index::dashboard_fixture::run(args, &mut ui).and_then(|exit_code| {
            ui.flush()
                .context("flush index dashboard fixture output")
                .map(|()| exit_code)
        });
    Some(match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            let summary = format!("{error:#}");
            let document = crate::ui::diagnostic(
                ui.stderr_context(),
                crate::ui::Diagnostic {
                    level: crate::ui::DiagnosticLevel::Error,
                    summary: &summary,
                    detail: None,
                    fields: &[],
                    action: None,
                },
            );
            let _ = ui.write_stderr(&document);
            let _ = ui.flush();
            ExitCode::FAILURE
        }
    })
}

fn render_unhandled_command_error(error: &anyhow::Error) -> Result<()> {
    let arguments = std::env::args_os().collect::<Vec<_>>();
    let machine_output = scan_machine_output_hint(&arguments);
    let mode = if machine_output {
        ColorMode::Never
    } else {
        scan_color_mode(arguments).unwrap_or(ColorMode::Auto)
    };
    let mut ui = Ui::stdio(mode);
    render_generic_command_error(error, machine_output, &mut ui)?;
    ui.flush().context("flush pre-dispatch error")
}

pub(crate) fn resolve_history_data_root(command_root: Option<PathBuf>) -> Result<PathBuf> {
    if env::var_os("CTX_DATA_ROOT").is_some() {
        ctx_history_platform::managed_data_root().context("resolve managed ctx data root")?;
    }
    command_root
        .map(Ok)
        .unwrap_or_else(default_data_root)
        .context("resolve ctx data root")
}

pub(crate) fn run_cli() -> Result<()> {
    let mut cli = parse_cli_from(env::args_os())?;
    if cli.server.is_some()
        && !matches!(
            &cli.command,
            CommandRoot::Search(_) | CommandRoot::Show(_) | CommandRoot::Mcp(_)
        )
    {
        anyhow::bail!("--server is supported by search, show, and mcp serve");
    }
    if let Some(name) = &cli.server {
        let observer: Option<crate::remote_history::RemoteObserver> =
            if matches!(&cli.command, CommandRoot::Mcp(_)) {
                None // The MCP finalizer owns its delivered tool terminals.
            } else {
                crate::engine_telemetry::EngineTelemetry::optional(cli.data_root.clone()).map(
                    |owner| {
                        let owner = std::sync::Mutex::new(owner);
                        std::sync::Arc::new(move |terminal| {
                            if let Ok(mut owner) = owner.try_lock() {
                                owner
                                    .record(&[crate::engine_telemetry::remote(terminal, false)
                                        .into_event()]);
                            }
                        }) as crate::remote_history::RemoteObserver
                    },
                )
            };
        return crate::remote_history::run_with_observer(
            cli.command,
            cli.data_root,
            name,
            cli.color.into(),
            observer,
        );
    }
    cli.command = match cli.command {
        CommandRoot::Hosted(command) => {
            let observers = if command.needs_live_observers() {
                crate::product_runtime::hosted(cli.data_root.as_deref())
            } else {
                crate::product_runtime::hosted_after_completion(cli.data_root.as_deref(), &command)
            };
            let result = crate::hosted::run_with_observers(
                &command,
                cli.data_root.as_deref(),
                cli.color.into(),
                observers.clone(),
            );
            crate::product_runtime::finish(&observers);
            return result;
        }
        CommandRoot::Unified(command) => {
            let status = command.run(cli.data_root);
            if status == 0 {
                return Ok(());
            }
            return Err(EngineExit(status).into());
        }
        command => command,
    };
    if let CommandRoot::Search(args) = &cli.command {
        crate::unified_search::validate(args)?;
    }
    cli.command = match cli.command {
        CommandRoot::Search(args) if args.scope != crate::unified_search::SearchScope::History => {
            return crate::unified_search::run(args, cli.data_root, cli.color.into());
        }
        command => command,
    };
    if let CommandRoot::Status(args) = &cli.command {
        if let Some(seconds) = args.sample {
            return crate::commands::status::diagnostics::run(
                args,
                cli.data_root.as_deref(),
                seconds,
                quiet_output(cli.quiet),
            );
        }
    }
    semantic::initialize()?;
    // Installation inventory must bypass config migration and startup reconciliation.
    if let CommandRoot::Daemon(crate::DaemonArgs {
        command: DaemonCommand::Status(args),
    }) = &cli.command
    {
        if args.all {
            let mut ui = Ui::stdio(cli.color.into());
            ctx_cli_presentation::commands::daemon::run_registered_status(
                &ctx_daemon_cli::registered_daemon_status()?,
                args.format.into(),
                &mut ui,
            )?;
            return ui.flush().context("flush daemon inventory");
        }
    }

    cli.command = match cli.command {
        CommandRoot::Mcp(args) => {
            let data_root = resolve_history_data_root(cli.data_root)?;
            return mcp::run(args, data_root);
        }
        command => command,
    };
    let started = Instant::now();
    let output_measurement = OutputMeasurement::start();
    integrations::refresh_existing_managed_skills_on_startup(&cli.command);
    let mut ui = Ui::stdio(cli.color.into());
    if should_reconcile_man_pages(&cli.command) {
        ctx_upgrade_engine::reconcile_current_man_pages(|| {
            docs::managed_man_bundle(&crate::Cli::command())
        });
    }
    let json_output = command_json_output(&cli.command);
    let machine_output = command_machine_readable_output(&cli.command, json_output);
    let _analytics_delivery_failure_output =
        analytics::quiet_delivery_failure_output(machine_output);
    let deprecated_controls = DeprecatedControls::detect();
    if command_deprecation_warning_eligible(&cli.command) {
        if let Some(warning) = deprecated_controls.warning() {
            let detail = warning
                .strip_prefix("warning: ")
                .unwrap_or(warning.as_str());
            let document = diagnostic(
                ui.stderr_context(),
                Diagnostic {
                    level: DiagnosticLevel::Warning,
                    summary: "Deprecated environment variables detected",
                    detail: Some(detail),
                    fields: &[],
                    action: None,
                },
            );
            ui.write_stderr(&document)?;
        }
    }
    let usage_control_action = matches!(
        &cli.command,
        CommandRoot::Status(args) if args.usage.is_some()
    );
    let quiet = quiet_output(cli.quiet);
    let data_root = resolve_history_data_root(cli.data_root.clone())?;
    if let CommandRoot::Search(args) = &mut cli.command {
        if ctx_history_archive::is_archive_root(&data_root)? {
            // Archive generations are refreshed by restore, not native capture.
            // Keep ordinary read validation and pinning on the existing path.
            args.history.refresh = CliRefreshArg::Off;
        }
    }
    let local_usage_authority =
        crate::observability_composition::local_usage_storage_authority(&data_root);
    if usage_control_action {
        let CommandRoot::Status(args) = cli.command else {
            unreachable!("usage controls are status commands");
        };
        let Some(mode) = args.usage else {
            unreachable!("usage control mode was checked above");
        };
        return run_usage_action(
            mode,
            &data_root,
            &local_usage_authority,
            args.format.is_json(),
            quiet,
            &mut ui,
        );
    }
    let components = matches!(
        &cli.command,
        CommandRoot::Status(_) | CommandRoot::Doctor(_)
    )
    .then(|| match ctx_graph::optional_database(None) {
        Ok(database) => crate::unified_health::UnifiedHealth::inspect(database.as_deref()),
        Err(_) => crate::unified_health::UnifiedHealth::unavailable(),
    });
    let daemon_autostart_trigger = match command_daemon_autostart_trigger(&cli.command) {
        Some(_) if ctx_history_archive::is_archive_root(&data_root)? => None,
        trigger => trigger,
    };
    let operation_descriptor = command_operation_descriptor(&cli.command);
    let mut analytics_draft =
        ClientOperationDraft::from_descriptor(operation_descriptor, json_output);
    let mut provider_refreshes = ProviderRefreshCollector::default();
    let mut config =
        match AppConfig::load_with_deprecated_controls(&data_root, &deprecated_controls) {
            Ok(config) => config,
            Err(error)
                if command_is_status_report(&cli.command)
                    && ctx_app_config::is_removed_cloud_mode_error(&error) =>
            {
                return removed_cloud_config_failure(json_output, components.as_ref(), &mut ui);
            }
            Err(_) if command_is_status_report(&cli.command) => {
                return malformed_config_failure(json_output, components.as_ref(), &mut ui);
            }
            Err(_) if matches!(&cli.command, CommandRoot::Doctor(_)) => {
                return crate::commands::doctor::malformed_config_failure_with_components(
                    json_output,
                    components.as_ref(),
                    &mut ui,
                );
            }
            Err(_)
                if matches!(
                    &cli.command,
                    CommandRoot::Docs(_) | CommandRoot::Integrations(_)
                ) =>
            {
                return run_config_independent_command(cli.command, &mut ui);
            }
            Err(_) if matches!(&cli.command, CommandRoot::Stats(_)) => {
                return malformed_stats_config_failure(json_output, &mut ui);
            }
            Err(_) if command_can_report_malformed_config(&cli.command) => {
                // Daemon status reads retained lifecycle/config-reload state. Keep
                // that diagnostic available when the malformed file is itself the
                // reload failure being diagnosed; ordinary commands remain strict.
                let mut fallback = AppConfig::default();
                fallback.analytics.enabled = false;
                fallback.local_usage.enabled =
                    ctx_app_config::resolve_local_usage_control(&data_root).effective_on_startup();
                fallback
            }
            Err(error) => return Err(error),
        };
    crate::semantic::bind_embedding_auth_endpoint(&config);
    if let Some(draft) = analytics_draft.as_mut() {
        draft.set_deprecated_controls(deprecated_controls.nonprivacy_analytics_ids().as_deref());
    }
    let usage_control =
        crate::observability_composition::usage_control_snapshot(config.local_usage.enabled);
    let mut local_usage_draft = if usage_control.enabled() {
        let descriptor = command_operation_descriptor(&cli.command);
        local_usage::CliUsage::from_descriptor(&descriptor)
    } else {
        local_usage::CliUsage::excluded()
    };

    let search_operation = matches!(&cli.command, CommandRoot::Search(_));
    let blame_operation = matches!(&cli.command, CommandRoot::Blame(_));
    let foreground_finite_wait = command_uses_foreground_finite_wait(&cli.command);
    let execute_command = || match cli.command {
        CommandRoot::Unified(_) | CommandRoot::Hosted(_) => {
            anyhow::bail!("independent command reached history dispatch")
        }
        CommandRoot::Blame(args) => crate::commands::blame::run(
            args,
            &data_root,
            analytics_draft
                .as_mut()
                .expect("Blame has a terminal draft")
                .blame_mut(),
            &mut ui,
        ),
        CommandRoot::Setup(args) => run_setup(
            args,
            data_root.clone(),
            analytics_draft
                .as_mut()
                .expect("setup has a telemetry draft")
                .setup_mut(),
            &mut provider_refreshes,
            quiet,
            &mut config,
            &mut ui,
        ),
        CommandRoot::Semantic(args) => {
            run_semantic(args, data_root.clone(), quiet, &mut config, &mut ui)
        }
        CommandRoot::Status(args) => run_status(
            args,
            &data_root,
            &config,
            quiet,
            analytics_draft
                .as_mut()
                .expect("status has a telemetry draft")
                .status_mut(),
            &local_usage_authority,
            &usage_control,
            components.as_ref(),
            &mut ui,
        ),
        CommandRoot::Stats(args) => {
            run_stats(args, &local_usage_authority, &usage_control, &mut ui)
        }
        CommandRoot::Index(args) => run_index(
            args,
            data_root.clone(),
            quiet,
            analytics_draft
                .as_mut()
                .expect("index has a telemetry draft")
                .index_mut(),
            &mut ui,
        ),
        CommandRoot::Sources(args) => run_sources(
            args,
            crate::commands::sources::SourcesEnvironment {
                data_root: data_root.clone(),
                home_dir: crate::identity::home_dir(),
                automatic_provider_discovery: config.automatic_source_discovery_enabled(),
                provider_roots: config.provider_root_definitions(),
            },
            analytics_draft
                .as_mut()
                .expect("sources has a telemetry draft")
                .sources_mut(),
            &mut local_usage_draft,
            &mut ui,
        ),
        CommandRoot::Import(args) => run_import(
            args,
            data_root.clone(),
            analytics_draft
                .as_mut()
                .expect("import has a telemetry draft")
                .import_mut(),
            &mut provider_refreshes,
            &config,
            &mut ui,
        ),
        CommandRoot::Show(args) => run_show(
            args,
            data_root.clone(),
            analytics_draft
                .as_mut()
                .expect("show has a telemetry draft")
                .show_mut(),
            &mut local_usage_draft,
            &mut ui,
        ),
        CommandRoot::List(args) => run_list(
            args,
            data_root.clone(),
            analytics_draft
                .as_mut()
                .expect("list has a telemetry draft")
                .show_mut(),
            &mut local_usage_draft,
            &mut ui,
        ),
        CommandRoot::Sessions(args) => {
            ctx_cli_presentation::commands::sessions::run_sessions_with_draft(
                args,
                data_root.clone(),
                analytics_draft.as_mut(),
                &mut local_usage_draft,
                &mut ui,
            )
        }
        CommandRoot::Locate(args) => run_locate(
            args,
            data_root.clone(),
            analytics_draft
                .as_mut()
                .expect("locate has a telemetry draft")
                .locate_mut(),
            &mut local_usage_draft,
            &mut ui,
        ),
        CommandRoot::Search(args) => run_search(
            args.history,
            data_root.clone(),
            analytics_draft
                .as_mut()
                .expect("search has a telemetry draft")
                .search_mut(),
            ctx_history_cli::HistoryCliConfig {
                daemon_enabled: config.indexing_runs_daemon(),
                scheduled_indexing: config.indexing.mode == ctx_app_config::IndexingMode::Scheduled,
                semantic_search_enabled: config.semantic_search_enabled(),
                semantic_executor: config.semantic_embedding_executor().clone(),
                local_usage_enabled: config.local_usage.enabled,
                automatic_provider_discovery: config.automatic_source_discovery_enabled(),
                provider_roots: config.provider_root_definitions(),
            },
            &mut local_usage_draft,
            &mut ui,
        ),
        CommandRoot::Docs(args) => docs::run(
            args,
            analytics_draft
                .as_mut()
                .expect("docs has a telemetry draft")
                .docs_mut(),
            &mut local_usage_draft,
            &mut ui,
            &crate::Cli::command(),
        ),
        CommandRoot::Integrations(args) => integrations::run(
            args,
            ctx_agent_application::ProductIdentity {
                name: "ctx",
                version: env!("CARGO_PKG_VERSION"),
            },
            analytics_draft
                .as_mut()
                .expect("integrations has a telemetry draft")
                .integration_mut(),
            &mut ui,
        ),
        CommandRoot::Mcp(args) => mcp::run(args, data_root.clone()),
        CommandRoot::Daemon(args) => {
            semantic::run_daemon_command(args, data_root.clone(), &config, &mut ui)
        }
        CommandRoot::Upgrade(args) => upgrade::run(
            args,
            data_root.clone(),
            config.clone(),
            analytics_draft
                .as_mut()
                .expect("upgrade has a telemetry draft")
                .upgrade_mut(),
            &mut ui,
        ),
        CommandRoot::Doctor(args) => run_doctor(
            args,
            data_root.clone(),
            analytics_draft
                .as_mut()
                .expect("doctor has a telemetry draft")
                .doctor_mut(),
            components.as_ref(),
            &mut ui,
        ),
    };
    let result = if foreground_finite_wait {
        crate::foreground_interrupt::with_scope(execute_command)
    } else {
        execute_command()
    };
    let foreground_interrupted = ctx_daemon_cli::foreground_result_interrupted(&result);
    let ui_broken_pipe = ui.broken_pipe_observed()
        && result
            .as_ref()
            .err()
            .is_some_and(ctx_terminal::error_has_broken_pipe_cause);
    let output_started = Instant::now();
    let (rendered_error, search_error_render_failure) = match render_command_result_error(
        &result,
        json_output,
        machine_output,
        search_operation,
        &mut ui,
    ) {
        Ok(rendered_error) => (rendered_error, None),
        Err(error) if search_operation || blame_operation => (None, Some(error)),
        Err(error) => return Err(error),
    };
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let delivery_result = if search_operation || blame_operation {
        ui.flush()
            .map_err(finalization::FinalOutputFlushError::StructuredUi)
            .and_then(|()| flush_cli_output(&mut stdout, &mut stderr))
            .map_err(Into::into)
    } else {
        // Preserve the released non-Search ordering: buffered UI failure
        // returns here; final process-stream failure is returned after the
        // analytics and the daemon post-command hook below. Interruption is
        // the sole exception: delivery failures stay secondary to exit 130.
        match ui
            .flush()
            .map_err(finalization::FinalOutputFlushError::StructuredUi)
        {
            Ok(()) => flush_cli_output(&mut stdout, &mut stderr).map_err(Into::into),
            Err(error) if foreground_interrupted => Err(error.into()),
            Err(error) => return Err(error.into()),
        }
    };
    let output_duration = output_started.elapsed();
    let duration = started.elapsed();
    let output_result =
        delivery_result.and_then(|()| search_error_render_failure.map_or(Ok(()), Err));
    if output_result.is_ok() {
        local_usage::record_best_effort(&local_usage_authority, &usage_control, || {
            if blame_operation {
                Some(local_usage::CompletedOperation::blame(
                    local_usage::Surface::Cli,
                    result.is_ok(),
                    0,
                    duration,
                ))
            } else {
                complete_local_usage(
                    local_usage_draft,
                    result.is_ok(),
                    duration,
                    output_measurement.total_bytes(),
                )
            }
        });
    }
    drop(output_measurement);
    let search_output_served = search_operation.then(|| {
        record_search_final_delivery(
            analytics_draft
                .as_mut()
                .expect("search has a telemetry draft")
                .search_mut(),
            output_result.is_ok(),
            output_duration,
        )
    });
    let blame_output_served = blame_operation.then(|| {
        let facts = analytics_draft
            .as_mut()
            .expect("Blame has a terminal draft")
            .blame_mut();
        let served = output_result.is_ok() && facts.output_served != Some(false);
        facts.output_served = Some(served);
        if output_result.is_err() {
            facts.failure = Some(crate::analytics::BlameFailure {
                class: crate::analytics::BlameFailureClass::Output,
                phase: crate::analytics::BlameFailurePhase::Output,
            });
        }
        served
    });
    let mut events = provider_refreshes.finish();
    if let Some(draft) = analytics_draft {
        if draft.should_emit() {
            events.push(draft.finish(
                result.is_ok()
                    && search_output_served.unwrap_or(true)
                    && blame_output_served.unwrap_or(true),
                duration,
            ));
        }
    }
    let output_result = record_analytics_after_output(output_result, || {
        analytics::send_batch(&data_root, &events);
    });
    if result.is_ok() {
        if let Some(trigger) = daemon_autostart_trigger {
            semantic::maybe_autostart_daemon(&data_root, &config, trigger);
        }
    }
    if ui_broken_pipe {
        return Err(finalization::FinalOutputFlushError::broken_pipe_ui().into());
    }
    ctx_daemon_cli::finish_foreground_result(result, || {
        output_result?;
        rendered_error.map_or(Ok(()), Err)
    })
}

fn should_reconcile_man_pages(command: &CommandRoot) -> bool {
    !matches!(
        command,
        CommandRoot::Docs(args) if matches!(&args.command, Some(docs::DocsCommand::Man(_)))
    )
}

fn command_uses_foreground_finite_wait(command: &CommandRoot) -> bool {
    matches!(command, CommandRoot::Setup(args) if args.wait && !args.no_daemon)
        || matches!(command, CommandRoot::Import(_))
        || matches!(command, CommandRoot::Search(args) if args.refresh == CliRefreshArg::Wait)
}

fn render_command_result_error(
    result: &Result<()>,
    json_output: bool,
    machine_output: bool,
    search_operation: bool,
    ui: &mut Ui,
) -> Result<Option<anyhow::Error>> {
    if ctx_daemon_cli::foreground_result_interrupted(result)
        || (ui.broken_pipe_observed()
            && result
                .as_ref()
                .err()
                .is_some_and(ctx_terminal::error_has_broken_pipe_cause))
    {
        return Ok(None);
    }
    let rendered_error = if let Err(error) = result {
        if error.is::<RenderedJsonError>() || error.is::<RenderedCliError>() {
            Some(RenderedCliError.into())
        } else if json_output {
            if let Some(error) =
                error.downcast_ref::<presentation_limit::PresentationOutputLimitError>()
            {
                write_machine_error(
                    search_operation,
                    ui,
                    &serde_json::to_string(
                        &presentation_limit::presentation_output_limit_error_json(error),
                    )?,
                )?;
                Some(RenderedJsonError.into())
            } else if let Some(error) = error.downcast_ref::<semantic::SemanticNotReady>() {
                write_machine_error(
                    search_operation,
                    ui,
                    &serde_json::to_string(&error.structured())?,
                )?;
                Some(RenderedJsonError.into())
            } else if let Some(error) =
                error.downcast_ref::<ctx_daemon_cli::SemanticCompletionError>()
            {
                write_machine_error(
                    search_operation,
                    ui,
                    &serde_json::to_string(&semantic_completion_error::structured(error))?,
                )?;
                Some(RenderedJsonError.into())
            } else {
                write_machine_error(search_operation, ui, &format!("Error: {error:?}"))?;
                Some(RenderedCliError.into())
            }
        } else {
            render_generic_command_error(error, machine_output, ui)?;
            Some(RenderedCliError.into())
        }
    } else {
        None
    };
    Ok(rendered_error)
}

fn write_machine_error(search_operation: bool, ui: &mut Ui, message: &str) -> Result<()> {
    if search_operation {
        writeln!(ui.stderr_writer(), "{message}")?;
    } else {
        eprintln!("{message}");
    }
    Ok(())
}

fn render_generic_command_error(
    error: &anyhow::Error,
    machine_output: bool,
    ui: &mut Ui,
) -> Result<()> {
    if machine_output {
        writeln!(ui.stderr_writer(), "Error: {error:?}")?;
        return Ok(());
    }
    let message = error.to_string();
    let detail = error
        .chain()
        .skip(1)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
    let document = outcome(
        ui.stderr_context(),
        Outcome {
            state: OutcomeState::Error,
            title: &message,
            detail: (!detail.is_empty()).then_some(detail.as_str()),
        },
    );
    ui.write_stderr(&document)?;
    Ok(())
}

fn write_clap_output(error: &clap::Error, ui: &mut Ui) -> Result<()> {
    write_clap_output_with_line_ends(error, ui, false)
}

fn write_human_clap_output(error: &clap::Error, ui: &mut Ui) -> Result<()> {
    write_clap_output_with_line_ends(error, ui, true)
}

fn write_clap_output_with_line_ends(
    error: &clap::Error,
    ui: &mut Ui,
    trim_line_ends: bool,
) -> Result<()> {
    let rendered = error.render();
    if error.use_stderr() {
        let rendered = if ui.stderr_context().color_enabled() {
            rendered.ansi().to_string()
        } else {
            rendered.to_string()
        };
        let rendered = if trim_line_ends {
            crate::ui::trim_terminal_line_ends(&rendered)
        } else {
            rendered
        };
        write!(ui.stderr_writer(), "{rendered}")?;
    } else {
        let rendered = if ui.stdout_context().color_enabled() {
            rendered.ansi().to_string()
        } else {
            rendered.to_string()
        };
        let rendered = if trim_line_ends {
            crate::ui::trim_terminal_line_ends(&rendered)
        } else {
            rendered
        };
        write!(ui.stdout_writer(), "{rendered}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

/// Documentation and explicit agent setup remain usable if history configuration
/// is broken. No fallback configuration may silently re-enable telemetry.
fn run_config_independent_command(command: CommandRoot, ui: &mut Ui) -> Result<()> {
    let result = match command {
        CommandRoot::Docs(args) => docs::run(
            args,
            &mut DocsTelemetry::default(),
            &mut local_usage::CliUsage::excluded(),
            ui,
            &crate::Cli::command(),
        ),
        CommandRoot::Integrations(args) => integrations::run(
            args,
            ctx_agent_application::ProductIdentity {
                name: "ctx",
                version: env!("CARGO_PKG_VERSION"),
            },
            &mut IntegrationTelemetry::default(),
            ui,
        ),
        _ => anyhow::bail!("command requires valid history configuration"),
    };
    ui.flush()
        .context("flush independent setup/documentation output")?;
    result
}

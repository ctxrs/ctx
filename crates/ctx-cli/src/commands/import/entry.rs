use std::path::PathBuf;

use anyhow::{ensure, Result};
use ctx_history_ingest_application::{ImportPathNotFound, ImportTotals, IngestReport};

use crate::analytics::{
    bytes_bucket, count_bucket, ImportFailureScope as AnalyticsImportFailureScope,
    ImportFailureType as AnalyticsImportFailureType, ImportOutcome as AnalyticsImportOutcome,
    ImportTelemetry, ProviderRefreshTrigger,
};
use crate::ui::Ui;
use crate::ImportArgs;

use super::{
    application_adapter::CliImportHost,
    provider_refresh::{ProviderRefreshCollector, ProviderRefreshRuntimeFacts},
};

pub(crate) fn run_import(
    args: ImportArgs,
    data_root: PathBuf,
    telemetry: &mut ImportTelemetry,
    provider_refreshes: &mut ProviderRefreshCollector,
    config: &ctx_app_config::AppConfig,
    ui: &mut Ui,
) -> Result<()> {
    let json = args.format.is_json();
    let request = import_request(&args);
    if ctx_history_archive::is_archive_root(&data_root)? {
        let report = complete_restored_import(&data_root, &args, &request, ui)?;
        insert_import_report_analytics(telemetry, &report);
        return write_import_report(&report, json, ui);
    }
    provider_refreshes.start_timing();
    let mut host = CliImportHost::new(
        crate::semantic::ImportSemanticCompletion::from_import_config(config),
        config.blame.enabled && !args.no_blame,
    );
    let config_snapshot = crate::history_config::CliHistoryConfigSnapshot::new(config);
    let report = ctx_history_cli::run_import_application(
        request,
        &data_root,
        crate::identity::home_dir(),
        &config_snapshot,
        &mut host,
        ui,
    );
    provider_refreshes.stop_timing();
    let report = match report {
        Ok(report) => report,
        Err(err) => {
            insert_import_error_analytics(telemetry, &err);
            record_terminal_import_failure(provider_refreshes, &err);
            if let Some(diagnostic) = err.downcast_ref::<ImportPathNotFound>() {
                if args.progress == crate::progress::ProgressArg::Json {
                    let rendered =
                        ctx_cli_presentation::commands::render_import_path_not_found_plain(
                            diagnostic.path(),
                        );
                    let message = rendered
                        .strip_suffix('\n')
                        .expect("import path diagnostic ends with one newline");
                    ctx_history_cli::ProgressReporter::new(
                        ui,
                        ctx_history_cli::ProgressMode::Json,
                        json,
                        "import",
                        0,
                    )
                    .failure("failed", message)?;
                } else if json {
                    let rendered =
                        ctx_cli_presentation::commands::render_import_path_not_found_plain(
                            diagnostic.path(),
                        );
                    ui.write_stderr_bytes(rendered.as_bytes())?;
                } else {
                    let document = ctx_cli_presentation::commands::render_import_path_not_found(
                        ui.stderr_context(),
                        diagnostic.path(),
                    );
                    ui.write_stderr(&document)?;
                }
                return Err(ctx_cli_presentation::rendered_cli_error());
            }
            return Err(err);
        }
    };
    record_application_facts(
        &report,
        telemetry,
        provider_refreshes,
        ProviderRefreshTrigger::Import,
    );
    insert_import_report_analytics(telemetry, &report);
    write_import_report(&report, json, ui)
}

fn complete_restored_import(
    data_root: &std::path::Path,
    args: &ImportArgs,
    request: &ctx_history_cli::ImportRequest,
    ui: &mut Ui,
) -> Result<IngestReport> {
    ensure!(
        request.all && request.history_source_manifests.is_empty() && !request.reset_cursor,
        "archive-owned history is updated with `ctx archive restore`; use `ctx import --all` to complete Blame indexing"
    );
    let pin = crate::commands::pin_restored_generation(data_root)?;
    let index = pin.verified_index();
    if !args.no_blame {
        let mut progress = ctx_history_cli::ProgressReporter::new(
            ui,
            request.progress,
            args.format.is_json(),
            "import",
            0,
        );
        crate::semantic::complete_attribution(data_root, &pin, &mut progress)?;
    }
    Ok(IngestReport {
        resume: request.resume,
        totals: ImportTotals {
            current_source_count: Some(index.certified_source_count()),
            current_indexed_sessions: Some(index.session_count()?),
            current_indexed_documents: Some(index.document_count()),
            ..ImportTotals::default()
        },
        sources: Vec::new(),
        telemetry: None,
        provider_refresh: None,
        core_publication: None,
    })
}

fn write_import_report(report: &IngestReport, json: bool, ui: &mut Ui) -> Result<()> {
    if json {
        crate::output::print_json(ctx_history_cli::import_report_json(report))?;
    } else {
        let document = ctx_history_cli::render_import_report_human(ui.stdout_context(), report);
        ui.write_stdout(&document)?;
    }
    if let Some(error) = ctx_history_cli::import_completion_error(report) {
        return Err(error);
    }
    Ok(())
}

fn record_terminal_import_failure(
    provider_refreshes: &mut ProviderRefreshCollector,
    error: &anyhow::Error,
) -> bool {
    let Some(terminal) = error.chain().find_map(|cause| {
        cause.downcast_ref::<crate::semantic::SourceBackedRefreshTerminalError>()
    }) else {
        return false;
    };
    let outcome = terminal.outcome();
    provider_refreshes.record_terminal_core_failure(
        ProviderRefreshTrigger::Import,
        Some(outcome.code()),
        outcome.retryable(),
    );
    true
}

pub(crate) fn insert_import_report_analytics(
    telemetry: &mut ImportTelemetry,
    report: &IngestReport,
) {
    let (outcome, failure_scope) = ctx_history_cli::import_report_outcome(&report.totals);
    telemetry.outcome = Some(match outcome {
        "success" => AnalyticsImportOutcome::Success,
        "failure" => AnalyticsImportOutcome::Failure,
        "completed_with_rejections" => AnalyticsImportOutcome::CompletedWithRejections,
        "completed_with_source_failures" => AnalyticsImportOutcome::CompletedWithSourceFailures,
        _ => AnalyticsImportOutcome::CompletedWithRejectionsAndSourceFailures,
    });
    telemetry.failure_scope = Some(match failure_scope {
        "none" => AnalyticsImportFailureScope::None,
        "record" => AnalyticsImportFailureScope::Record,
        "source" => AnalyticsImportFailureScope::Source,
        _ => AnalyticsImportFailureScope::RecordAndSource,
    });
    telemetry.failure_type = Some(
        match ctx_history_cli::import_report_failure_type(&report.totals) {
            "none" => AnalyticsImportFailureType::None,
            "record_rejection" => AnalyticsImportFailureType::RecordRejection,
            "source_failure" => AnalyticsImportFailureType::SourceFailure,
            _ => AnalyticsImportFailureType::RecordRejectionAndSourceFailure,
        },
    );
}

pub(crate) fn insert_import_error_analytics(
    telemetry: &mut ImportTelemetry,
    error: &anyhow::Error,
) {
    telemetry.outcome = Some(AnalyticsImportOutcome::Failure);
    telemetry.failure_scope = Some(match ctx_history_cli::import_error_scope(error).as_str() {
        "record" => AnalyticsImportFailureScope::Record,
        "source" => AnalyticsImportFailureScope::Source,
        "record_and_source" => AnalyticsImportFailureScope::RecordAndSource,
        _ => AnalyticsImportFailureScope::Invocation,
    });
    telemetry.failure_type = Some(match ctx_history_cli::import_failure_type(error).as_str() {
        "invalid_request" => AnalyticsImportFailureType::InvalidRequest,
        "io" => AnalyticsImportFailureType::Io,
        _ => AnalyticsImportFailureType::Other,
    });
}

fn import_request(args: &ImportArgs) -> ctx_history_cli::ImportRequest {
    ctx_history_cli::ImportRequest {
        provider: args
            .provider
            .map(|provider| provider.capture_provider().into()),
        path: args.path.clone(),
        relocate_from: args.relocate_from.clone(),
        history_source: args.history_source.clone(),
        history_source_manifests: args.history_source_manifest.clone(),
        reset_cursor: args.reset_cursor,
        input_format: args
            .input_format
            .map(crate::provider_args::ImportFormatArg::into_import_format),
        all: args.all,
        resume: args.resume,
        reconciliation_demand: if args.incremental {
            ctx_history_refresh::SourceBackedReconciliationDemand::Incremental
        } else {
            ctx_history_refresh::SourceBackedReconciliationDemand::Exhaustive
        },
        no_daemon: args.no_daemon,
        format: if args.format.is_json() {
            ctx_history_cli::OutputFormat::Json
        } else {
            ctx_history_cli::OutputFormat::Text
        },
        progress: match args.progress {
            crate::progress::ProgressArg::Auto => ctx_history_cli::ProgressMode::Auto,
            crate::progress::ProgressArg::Plain => ctx_history_cli::ProgressMode::Plain,
            crate::progress::ProgressArg::Json => ctx_history_cli::ProgressMode::Json,
            crate::progress::ProgressArg::None => ctx_history_cli::ProgressMode::None,
        },
    }
}

fn record_application_facts(
    outcome: &IngestReport,
    telemetry: &mut ImportTelemetry,
    provider_refreshes: &mut ProviderRefreshCollector,
    refresh_trigger: ProviderRefreshTrigger,
) {
    if let Some(facts) = outcome.telemetry {
        telemetry.sources_seen = Some(count_bucket(facts.sources_seen));
        telemetry.source_files = Some(count_bucket(facts.source_files));
        telemetry.source_bytes = Some(bytes_bucket(facts.source_bytes));
        telemetry.failed_sources = Some(count_bucket(facts.failed_sources));
        telemetry.sessions_imported = None;
        telemetry.events_imported = None;
        telemetry.edges_imported = None;
        telemetry.skipped = None;
        telemetry.rejected_records = None;
    }
    if let Some(facts) = outcome.provider_refresh.as_ref() {
        provider_refreshes.record_success_with_facts(
            facts.provider,
            refresh_trigger,
            &facts.summary,
            &facts.stats,
            ProviderRefreshRuntimeFacts::observed_success(facts.duration, &facts.summary),
        );
    }
    if let Some(facts) = outcome.core_publication {
        provider_refreshes.record_core_publication(
            ProviderRefreshTrigger::Import,
            facts.generation_changed,
            facts.source_failure_total,
            facts.rejected_record_total,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ctx_history_refresh::{RefreshOutcomeCode, RefreshTerminalOutcome};

    use crate::analytics::{
        Outcome, ProviderCoreResult, ProviderRefreshFailureScope, ProviderRefreshFailureType,
        ProviderRefreshResult, PublicEventV1, Surface,
    };

    use super::*;

    #[test]
    fn import_parser_maps_only_explicit_incremental_flag_to_incremental_demand() {
        use crate::cli::{Cli, CommandRoot};
        use clap::Parser;
        use ctx_history_refresh::SourceBackedReconciliationDemand;

        let selectors = [
            vec![],
            vec!["--all"],
            vec!["--provider", "codex"],
            vec!["--provider", "codex", "--path", "source.jsonl"],
            vec![
                "--input-format",
                "ctx-history-jsonl-v2",
                "--path",
                "source.jsonl",
            ],
            vec!["--history-source", "example/default"],
            vec!["--history-source-manifest", "plugin.json"],
            vec![
                "--provider",
                "codex",
                "--path",
                "new.jsonl",
                "--relocate-from",
                "old.jsonl",
            ],
        ];
        for selector in selectors {
            for resume in [false, true] {
                let mut argv = vec!["ctx", "import", "--no-daemon"];
                argv.extend(selector.iter().copied());
                if resume {
                    argv.push("--resume");
                }
                let Cli {
                    command: CommandRoot::Import(args),
                    ..
                } = Cli::try_parse_from(argv.iter().copied()).unwrap()
                else {
                    panic!("import args")
                };
                let exhaustive = import_request(&args);
                assert_eq!(
                    exhaustive.reconciliation_demand,
                    SourceBackedReconciliationDemand::Exhaustive
                );
                argv.push("--incremental");
                let Cli {
                    command: CommandRoot::Import(args),
                    ..
                } = Cli::try_parse_from(argv.iter().copied()).unwrap()
                else {
                    panic!("import args")
                };
                let mut incremental = import_request(&args);
                assert_eq!(
                    incremental.reconciliation_demand,
                    SourceBackedReconciliationDemand::Incremental
                );
                incremental.reconciliation_demand = SourceBackedReconciliationDemand::Exhaustive;
                assert_eq!(incremental, exhaustive);
            }
        }
        assert!(Cli::try_parse_from([
            "ctx",
            "import",
            "--incremental",
            "--all",
            "--provider",
            "codex"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "ctx",
            "import",
            "--incremental",
            "--reset-cursor",
            "--history-source",
            "example/default"
        ])
        .is_ok());
    }

    fn terminal_error(code: RefreshOutcomeCode, retryable: bool) -> anyhow::Error {
        crate::semantic::SourceBackedRefreshTerminalError::from(
            RefreshTerminalOutcome::new(
                code,
                retryable,
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                uuid::Uuid::nil().to_string(),
                None,
                None,
                None,
                Some("content-bearing raw terminal detail".to_owned()),
            )
            .unwrap(),
        )
        .into()
    }

    fn terminal_refresh(
        events: &[PublicEventV1],
    ) -> &crate::analytics::ForegroundProviderRefreshV1 {
        let [PublicEventV1::ProviderRefreshCompleted(event)] = events else {
            panic!("terminal import must emit exactly one provider refresh event");
        };
        assert_eq!(event.surface, Surface::Cli);
        assert_eq!(event.outcome, Outcome::Failure);
        event.foreground.as_ref().expect("terminal import facts")
    }

    #[test]
    fn explicit_import_terminal_failure_emits_one_cli_owned_bounded_event() {
        let error = terminal_error(RefreshOutcomeCode::MalformedSource, false);
        let mut collector = ProviderRefreshCollector::default();

        assert!(record_terminal_import_failure(&mut collector, &error));
        let events = collector.finish();
        let refresh = terminal_refresh(&events);

        assert_eq!(refresh.trigger, ProviderRefreshTrigger::Import);
        assert_eq!(refresh.provider, None);
        assert_eq!(refresh.refresh_result, ProviderRefreshResult::Failure);
        assert_eq!(refresh.core_result, ProviderCoreResult::Failure);
        assert_eq!(refresh.failure_scope, ProviderRefreshFailureScope::Source);
        assert_eq!(
            refresh.failure_type,
            ProviderRefreshFailureType::MalformedSource
        );
        assert_eq!(
            refresh.failure_code,
            crate::analytics::ProviderRefreshFailureCode::MalformedSource
        );
        assert!(!refresh.retryable);
        assert!(!refresh.work_remaining);
        assert_eq!(refresh.counts, None);
        assert!(!format!("{events:?}").contains("content-bearing raw terminal detail"));
    }

    #[test]
    fn automatic_import_terminal_failure_emits_one_retryable_unknown_source_event() {
        let error = terminal_error(RefreshOutcomeCode::SourceFailures, true);
        let mut collector = ProviderRefreshCollector::default();

        assert!(record_terminal_import_failure(&mut collector, &error));
        let events = collector.finish();
        let refresh = terminal_refresh(&events);

        assert_eq!(refresh.trigger, ProviderRefreshTrigger::Import);
        assert_eq!(refresh.provider, None);
        assert_eq!(refresh.refresh_result, ProviderRefreshResult::Failure);
        assert_eq!(refresh.core_result, ProviderCoreResult::Failure);
        assert_eq!(refresh.failure_scope, ProviderRefreshFailureScope::Source);
        assert_eq!(refresh.failure_type, ProviderRefreshFailureType::Unknown);
        assert_eq!(
            refresh.failure_code,
            crate::analytics::ProviderRefreshFailureCode::SourceFailures
        );
        assert!(refresh.retryable);
        assert!(refresh.work_remaining);
        assert_eq!(refresh.counts, None);
        assert!(!format!("{events:?}").contains("content-bearing raw terminal detail"));
    }
}

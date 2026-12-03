use std::path::PathBuf;

use clap::Args;

use crate::{
    output::JsonOutputFormat,
    progress::ProgressArg,
    provider_args::{parse_native_provider_arg, ImportFormatArg, NativeProviderArg},
};

#[derive(Debug, Args)]
pub struct ImportArgs {
    #[arg(
        long,
        value_parser = parse_native_provider_arg,
        hide_possible_values = true,
        help = "Import one provider, for example codex, claude, cursor, pi, copilot-cli, or opencode"
    )]
    pub provider: Option<NativeProviderArg>,
    #[arg(
        long,
        help = "Import exactly this path; native provider paths require --provider"
    )]
    pub path: Option<PathBuf>,
    #[arg(
        long = "relocate-from",
        requires = "path",
        conflicts_with_all = ["all", "history_source", "history_source_manifest"],
        help = "Relocate one active exact source from this unavailable path to --path"
    )]
    pub relocate_from: Option<PathBuf>,
    #[arg(
        long = "history-source",
        conflicts_with_all = ["provider", "path", "relocate_from", "input_format", "all"]
    )]
    pub history_source: Option<String>,
    #[arg(
        long = "history-source-manifest",
        conflicts_with_all = ["provider", "path", "relocate_from", "input_format"]
    )]
    pub history_source_manifest: Vec<PathBuf>,
    #[arg(long = "reset-cursor")]
    pub reset_cursor: bool,
    #[arg(
        long = "input-format",
        value_enum,
        requires = "path",
        conflicts_with_all = ["provider", "all", "history_source"]
    )]
    pub input_format: Option<ImportFormatArg>,
    #[arg(
        long,
        conflicts_with_all = ["provider", "path", "input_format", "history_source"]
    )]
    pub all: bool,
    #[arg(long)]
    pub resume: bool,
    #[arg(
        long,
        help = "Reuse unchanged history and reconcile supported appends; indexing mode is unchanged"
    )]
    pub incremental: bool,
    #[arg(
        long,
        help = "Do not start or restart the daemon; require an already-running daemon"
    )]
    pub no_daemon: bool,
    #[arg(
        long,
        help = "Skip this import's Blame indexing; automatic background indexing is unchanged"
    )]
    pub no_blame: bool,
    #[arg(long, value_enum, default_value_t = JsonOutputFormat::Text)]
    pub format: JsonOutputFormat,
    #[arg(long, value_enum, default_value_t = ProgressArg::Auto)]
    pub progress: ProgressArg,
}

impl ImportArgs {
    /// Converts the CLI arguments to the import application's request.
    pub fn request(&self) -> ctx_history_cli::ImportRequest {
        ctx_history_cli::ImportRequest {
            provider: self
                .provider
                .map(|provider| provider.capture_provider().into()),
            path: self.path.clone(),
            relocate_from: self.relocate_from.clone(),
            history_source: self.history_source.clone(),
            history_source_manifests: self.history_source_manifest.clone(),
            reset_cursor: self.reset_cursor,
            input_format: self.input_format.map(ImportFormatArg::into_import_format),
            all: self.all,
            resume: self.resume,
            reconciliation_demand: if self.incremental {
                ctx_history_refresh::SourceBackedReconciliationDemand::Incremental
            } else {
                ctx_history_refresh::SourceBackedReconciliationDemand::Exhaustive
            },
            no_daemon: self.no_daemon,
            format: if self.format.is_json() {
                ctx_history_cli::OutputFormat::Json
            } else {
                ctx_history_cli::OutputFormat::Text
            },
            progress: match self.progress {
                crate::progress::ProgressArg::Auto => ctx_history_cli::ProgressMode::Auto,
                crate::progress::ProgressArg::Plain => ctx_history_cli::ProgressMode::Plain,
                crate::progress::ProgressArg::Json => ctx_history_cli::ProgressMode::Json,
                crate::progress::ProgressArg::None => ctx_history_cli::ProgressMode::None,
            },
        }
    }
}

//! Daemon-owned semantic and refresh adapters exposed without final CLI types.

use std::path::Path;

use ctx_daemon_cli::{DaemonRuntimeConfig, SourceEpochStatus};

pub use ctx_daemon_cli::{
    coordinate_source_backed_refresh, coordinate_source_backed_refresh_with_retained_peer,
    SemanticNotReady, SemanticQueryAdapter,
};

/// Reports refresh readiness for native and archive-owned history roots.
pub fn source_epoch_status_report(
    data_root: &Path,
    config: &DaemonRuntimeConfig,
) -> anyhow::Result<SourceEpochStatus> {
    let mut source = ctx_daemon_cli::source_epoch_status_report(data_root, config)?;
    if !config.daemon.enabled
        && source.report["lexical"]["search_available"] == true
        && source.report["refresh"]["reason"] == "daemon_unavailable"
        && ctx_history_archive::is_archive_root(data_root)?
    {
        source.report["refresh"] =
            serde_json::json!({"status": "disabled", "reason": "archive_owned"});
    }
    Ok(source)
}

//! Daemon-owned semantic and refresh adapters exposed without final CLI types.

use std::path::Path;

use serde_json::{json, Value};

pub use ctx_daemon_cli::{
    coordinate_source_backed_refresh, coordinate_source_backed_refresh_with_retained_peer,
    SemanticNotReady, SemanticQueryAdapter,
};

/// Reports refresh as disabled for a searchable, manually indexed archive root.
pub fn report_archive_refresh(
    data_root: &Path,
    daemon_enabled: bool,
    report: &mut Value,
) -> anyhow::Result<()> {
    if !daemon_enabled
        && report["lexical"]["search_available"] == true
        && report["refresh"]["reason"] == "daemon_unavailable"
        && ctx_history_archive::is_archive_root(data_root)?
    {
        report["refresh"] = json!({"status": "disabled", "reason": "archive_owned"});
    }
    Ok(())
}

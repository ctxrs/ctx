pub(crate) mod blame;
pub(crate) mod doctor;
mod history_health;
pub(crate) mod import;
pub(crate) mod index;
pub(crate) mod list;
pub(crate) mod locate;
pub(crate) mod search;
pub(crate) mod semantic;
pub(crate) mod setup;
pub(crate) mod show;
/// Final-host compatibility names for MCP/cross-product adapters. Command
/// execution itself lives in `ctx-history-cli`.
pub(crate) mod source_index {
    pub(crate) use ctx_history_cli::{
        mcp_search_with_compact, mcp_show_event_application, mcp_show_session_application,
        normalize_mcp_search_request, validate_explicit_semantic_scope, McpSearchError,
        ShowApplicationError, SourceSearchRequest,
    };
}
pub(crate) mod sources;
pub(crate) mod stats;
pub(crate) mod status;

fn pin_restored_generation(
    data_root: &std::path::Path,
) -> anyhow::Result<ctx_daemon_cli::PinnedSourceBackedGeneration> {
    let pin = ctx_daemon_cli::pin_active_verified_generation(data_root)?;
    anyhow::ensure!(
        pin.verified_index()
            .try_manifest()?
            .sources
            .iter()
            .all(|source| source.observation().source().source_format() == "ctx_archive_v1"),
        "archive-owned history contains native sources"
    );
    Ok(pin)
}

//! Cross-provider black-box qualification for live JSONL append isolation and
//! concurrent session churn across Claude, Codex, Pi, and OMP.

use ctx_history_capture_composition::*;

#[path = "jsonl_live_append/live_append_isolation.rs"]
mod live_append_isolation;
#[path = "jsonl_live_append/live_append_regressions.rs"]
mod live_append_regressions;

fn fixture_provider_source_at(
    provider: ctx_history_core::CaptureProvider,
    source_format: &'static str,
    import_support: ProviderImportSupport,
    path: impl Into<std::path::PathBuf>,
) -> ProviderSource {
    ProviderSource {
        provider,
        path: path.into(),
        exists: true,
        source_format,
        source_kind: ProviderSourceKind::NativeHistory,
        import_support,
        catalog_support: ProviderCatalogSupport::None,
        status: ProviderSourceStatus::Available,
        unsupported_reason: None,
        route_provenance: Default::default(),
    }
}

mod test_support_paths {
    use std::{fs, io};

    pub(crate) fn tempdir() -> io::Result<tempfile::TempDir> {
        let temp_root = fs::canonicalize(std::env::temp_dir())?;
        tempfile::Builder::new()
            .prefix("ctx-history-capture-qualification-")
            .tempdir_in(temp_root)
    }
}

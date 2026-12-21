//! Rovo Dev provider resolution for the config/project resolver group.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::provider_sources::StaticProviderProbeCatalog;
use crate::provider_sources::{
    context::{DiscoveryContext, DiscoveryPlatform},
    selectors::{SelectorFormat, SelectorReader},
    types::{DiscoveryReport, ProviderSourceSpec},
};

use super::super::path_presence;
use super::{
    add_manual_issue, add_source, lexical_normalize, local_absolute_path, read_optional,
    string_setting, structured, supported_desktop_platform, OptionalDocument, StringSetting,
    INVALID_SELECTOR_REASON, MANUAL_SELECTOR_REASON, ROVO_FORMAT,
};

// Rovo Dev -----------------------------------------------------------------

pub(super) fn resolve(
    probes: &StaticProviderProbeCatalog,
    context: &DiscoveryContext,
    spec: &ProviderSourceSpec,
) -> DiscoveryReport {
    let mut report = DiscoveryReport::default();
    if !supported_desktop_platform(context) {
        return report;
    }
    // Rovo Dev CLI (`acli rovodev`) keeps its config and sessions in
    // `~/.rovodev`. Rovo CLI (`rovo`) replaces it and keeps the same layout in
    // `~/.rovo`. The Rovo Dev CLI root stays the winner whenever it exists, so
    // existing indexes are unchanged; Rovo CLI is selected only without it.
    let mut reader = SelectorReader::default();
    let rovo_cli = context.home().join(".rovo");
    let selected = match sessions_root(context, &mut reader, &context.home().join(".rovodev")) {
        Ok(root) if path_presence(&root).suppresses_fallback() || !rovo_cli.is_dir() => Ok(root),
        Ok(_) => sessions_root(context, &mut reader, &rovo_cli),
        Err(reason) => Err(reason),
    };
    match selected {
        Ok(root) => add_source(probes, &mut report, spec, root, ROVO_FORMAT),
        Err(reason) => add_manual_issue(&mut report, spec.provider, reason),
    }
    report
}

/// Resolves the sessions root that `<user_dir>/config.yml` selects.
fn sessions_root(
    context: &DiscoveryContext,
    reader: &mut SelectorReader,
    user_dir: &Path,
) -> Result<PathBuf, &'static str> {
    let config = user_dir.join("config.yml");
    match read_optional(reader, &config, SelectorFormat::Yaml) {
        Ok(OptionalDocument::Missing) => Ok(user_dir.join("sessions")),
        Ok(OptionalDocument::Empty) | Err(_) => Err(INVALID_SELECTOR_REASON),
        Ok(OptionalDocument::Present(document)) => {
            match string_setting(
                structured(&document).unwrap_or(&Value::Null),
                &["sessions", "persistenceDir"],
            ) {
                StringSetting::Missing => Ok(user_dir.join("sessions")),
                StringSetting::Value(raw) => {
                    let path = if raw == "~" {
                        context.home().to_path_buf()
                    } else if let Some(rest) = raw.strip_prefix("~/") {
                        context.home().join(rest)
                    } else if matches!(context.platform(), DiscoveryPlatform::Windows) {
                        if let Some(rest) = raw.strip_prefix("~\\") {
                            context.home().join(rest.replace('\\', "/"))
                        } else {
                            PathBuf::from(&raw)
                        }
                    } else {
                        PathBuf::from(&raw)
                    };
                    if !local_absolute_path(&path) {
                        return Err(MANUAL_SELECTOR_REASON);
                    }
                    Ok(lexical_normalize(&path))
                }
                StringSetting::Reset | StringSetting::Invalid => Err(INVALID_SELECTOR_REASON),
            }
        }
    }
}

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use ctx_history_capture_model::{
    ProviderRootDefinition, ProviderRootKind, MAX_CONFIGURED_PROVIDER_ROOTS,
};
use ctx_history_core::{parse_capture_provider_name, CaptureProvider};
use ctx_history_platform::platform_security::{
    establish_private_data_root, validate_provider_source_outside_data_root,
    verify_private_directory,
};
use ctx_history_source_discovery::provider_paths_equivalent;

mod durable_write;
mod loading;
mod local_usage;
mod mutation;
mod provider_roots;
mod removed_cloud_mode;
mod semantic;
mod toml_subset;

#[cfg(test)]
pub use mutation::add_claude_root;
pub use mutation::{
    add_provider_root_with_kind, persisted_daemon_enabled, persisted_indexing_mode,
    persisted_indexing_policy, remove_provider_root, restore_indexing_policy,
    set_auto_upgrade_mode, set_automatic_source_discovery_enabled, set_daemon_enabled,
    set_indexing_interval_minutes, set_indexing_mode, set_indexing_mode_and_interval_minutes,
    set_semantic_search_enabled, set_semantic_search_enabled_with_executor, write_default_config,
    ProviderRootMutation,
};
pub use removed_cloud_mode::is_removed_cloud_mode_error;
use removed_cloud_mode::RemovedCloudModeConfigError;
use semantic::parse_semantic_embedding_executor;
pub use semantic::SemanticConfig;

mod deprecated_controls;

pub use deprecated_controls::DeprecatedControls;
use durable_write::{write_config_durably, ConfigMutationLock};
use provider_roots::{
    validate_provider_root_existing_kind, validate_provider_root_kind, validate_provider_root_path,
    validate_provider_root_support, validate_root_selector,
};
use toml_subset::*;

pub const CONFIG_FILE: &str = "config.toml";
pub const AUTO_UPGRADE_DEFAULT_MODE: &str = "apply";
pub const DAEMON_MODE_ENV: &str = "CTX_DAEMON_MODE";
pub const INDEXING_MEMORY_MB_ENV: &str = "CTX_INDEXING_MEMORY_MB";
pub const INDEXING_WORKERS_ENV: &str = "CTX_INDEXING_WORKERS";
pub const LOCAL_USAGE_DEFAULT_ENABLED: bool = true;
pub const SEMANTIC_BUILTIN_THROTTLING_DEFAULT_ENABLED: bool = true;
pub const SEMANTIC_SEARCH_DEFAULT_ENABLED: bool = false;

pub fn normalized_analytics_environment_override() -> Option<bool> {
    let deprecated_controls = DeprecatedControls::detect();
    if deprecated_controls.disables_analytics() {
        return Some(false);
    }
    env::var_os("CTX_ANALYTICS_ENABLED")
        .map(|value| value.to_str().and_then(parse_bool_value).unwrap_or(false))
}

mod indexing;
pub use indexing::{
    IndexingConfig, IndexingMode, INDEXING_INTERVAL_MINUTES_DEFAULT, INDEXING_INTERVAL_MINUTES_MAX,
    INDEXING_INTERVAL_MINUTES_MIN, INDEXING_MEMORY_MB_MAX, INDEXING_MEMORY_MB_MIN,
    INDEXING_WORKERS_MAX, INDEXING_WORKERS_MIN,
};

#[cfg(any(test, feature = "test-support"))]
pub static TEST_LOCAL_USAGE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoUpgradeMode {
    Apply,
    Off,
}

impl AutoUpgradeMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Off => "off",
        }
    }

    pub const fn enabled(self) -> bool {
        matches!(self, Self::Apply)
    }
}

/// Selects which production daemon scheduler surface is active.
///
/// Configure this with `daemon.mode = "source-refresh-only"` or the
/// `CTX_DAEMON_MODE=source-refresh-only` environment override. Autostart
/// explicitly propagates the effective environment value to its child.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DaemonMode {
    #[default]
    Full,
    SourceRefreshOnly,
}

impl DaemonMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "full" => Some(Self::Full),
            "source-refresh-only" => Some(Self::SourceRefreshOnly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub analytics: AnalyticsConfig,
    pub local_usage: LocalUsageConfig,
    pub upgrade: UpgradeConfig,
    pub indexing: IndexingConfig,
    pub blame: BlameConfig,
    pub daemon: DaemonConfig,
    pub semantic: SemanticConfig,
    pub search: SearchConfig,
    pub sources: SourcesConfig,
    pub provider_roots: BTreeMap<String, ProviderRootDefinition>,
}

#[derive(Debug, Clone)]
pub struct AnalyticsConfig {
    pub enabled: bool,
    pub endpoint: String,
}

/// Controls foreground and background attribution indexing, retaining existing data.
#[derive(Debug, Clone)]
pub struct BlameConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct LocalUsageConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalUsageEnvOverride {
    Unset,
    Enabled,
    Disabled,
    Invalid,
}

impl LocalUsageEnvOverride {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unset => "none",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Invalid => "invalid",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalUsageControl {
    pub persisted_enabled: bool,
    pub effective_enabled: bool,
    pub environment_override: LocalUsageEnvOverride,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalUsageConfigState {
    Resolved(bool),
    Malformed,
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalUsageResolution {
    pub config_state: LocalUsageConfigState,
    pub environment_override: LocalUsageEnvOverride,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalUsageConfigSource {
    Missing,
    Text(String),
}

#[derive(Debug, Default)]
pub struct LocalUsageConfigResolver {
    cached: Option<(LocalUsageConfigSource, LocalUsageConfigState)>,
}

impl LocalUsageConfigResolver {
    pub fn resolve(&mut self, data_root: &Path) -> LocalUsageResolution {
        let path = AppConfig::config_path(data_root);
        let source = match mutation::read_config_text_migrating_retired_controls(&path) {
            Ok(Some(text)) => Some(LocalUsageConfigSource::Text(text)),
            Ok(None) => Some(LocalUsageConfigSource::Missing),
            Err(_) => None,
        };
        let config_state = match source {
            Some(source) => {
                if let Some((cached_source, cached_state)) = &self.cached {
                    if *cached_source == source {
                        *cached_state
                    } else {
                        self.cache_source(source)
                    }
                } else {
                    self.cache_source(source)
                }
            }
            None => LocalUsageConfigState::Unresolved,
        };
        LocalUsageResolution {
            config_state,
            environment_override: local_usage_env_override(),
        }
    }

    fn cache_source(&mut self, source: LocalUsageConfigSource) -> LocalUsageConfigState {
        let state = match &source {
            LocalUsageConfigSource::Missing => {
                LocalUsageConfigState::Resolved(LOCAL_USAGE_DEFAULT_ENABLED)
            }
            LocalUsageConfigSource::Text(text) => resolve_local_usage_config_text(text),
        };
        self.cached = Some((source, state));
        state
    }
}

impl LocalUsageResolution {
    pub fn effective_on_startup(self) -> bool {
        self.effective_after(None)
    }

    pub fn effective_after(self, previous: Option<bool>) -> bool {
        if matches!(
            self.environment_override,
            LocalUsageEnvOverride::Disabled | LocalUsageEnvOverride::Invalid
        ) {
            return false;
        }
        match self.config_state {
            LocalUsageConfigState::Resolved(persisted_enabled) => {
                effective_local_usage_enabled(persisted_enabled, self.environment_override)
            }
            LocalUsageConfigState::Malformed => false,
            LocalUsageConfigState::Unresolved => previous.unwrap_or(false),
        }
    }

    fn control(self) -> Option<LocalUsageControl> {
        let LocalUsageConfigState::Resolved(persisted_enabled) = self.config_state else {
            return None;
        };
        Some(LocalUsageControl {
            persisted_enabled,
            effective_enabled: effective_local_usage_enabled(
                persisted_enabled,
                self.environment_override,
            ),
            environment_override: self.environment_override,
        })
    }
}

#[derive(Debug, Clone)]
pub struct UpgradeConfig {
    pub auto: String,
    pub channel: String,
    pub interval: Duration,
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub mode: DaemonMode,
}

#[derive(Debug, Clone)]
pub struct SearchConfig {
    pub semantic: Option<bool>,
    semantic_source: SemanticSearchSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemanticSearchSource {
    Default,
    Config,
    Environment,
}

impl SemanticSearchSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Config => "config",
            Self::Environment => "environment",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SourcesConfig {
    pub automatic: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            analytics: AnalyticsConfig {
                // Product analytics are default-on and can be disabled by config or env.
                enabled: true,
                endpoint: "https://cli.ctx.rs/functions/v1/analytics".to_owned(),
            },
            local_usage: LocalUsageConfig {
                // Content-free local product-state aggregates are independent of analytics.
                enabled: LOCAL_USAGE_DEFAULT_ENABLED,
            },
            upgrade: UpgradeConfig {
                // Managed installs check and apply in the background unless explicitly disabled.
                auto: AUTO_UPGRADE_DEFAULT_MODE.to_owned(),
                channel: "stable".to_owned(),
                interval: Duration::from_secs(24 * 60 * 60),
            },
            indexing: IndexingConfig {
                mode: IndexingMode::Automatic,
                memory_mb: None,
                workers: None,
                interval_minutes: None,
            },
            blame: BlameConfig { enabled: true },
            daemon: DaemonConfig {
                mode: DaemonMode::Full,
            },
            semantic: SemanticConfig::default(),
            search: SearchConfig {
                semantic: None,
                semantic_source: SemanticSearchSource::Default,
            },
            sources: SourcesConfig { automatic: true },
            provider_roots: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    /// Whether a long-lived background daemon maintains the index (`auto`
    /// or `scheduled`).
    pub const fn indexing_runs_daemon(&self) -> bool {
        self.indexing.mode.runs_daemon()
    }

    /// Whether background indexing reacts to filesystem events.
    pub const fn indexing_watches_filesystem(&self) -> bool {
        self.indexing.mode.watches_filesystem()
    }

    pub const fn indexing_memory_mb(&self) -> Option<usize> {
        self.indexing.memory_mb
    }

    pub const fn indexing_memory_bytes(&self) -> Option<usize> {
        match self.indexing.memory_mb {
            Some(mb) => mb.checked_mul(1024 * 1024),
            None => None,
        }
    }

    pub const fn indexing_workers(&self) -> Option<usize> {
        self.indexing.workers
    }

    pub fn auto_upgrade_mode(&self) -> AutoUpgradeMode {
        if self.upgrade.auto.eq_ignore_ascii_case("apply") {
            AutoUpgradeMode::Apply
        } else {
            AutoUpgradeMode::Off
        }
    }

    pub fn auto_upgrade_enabled(&self) -> bool {
        self.auto_upgrade_mode().enabled()
    }

    pub fn semantic_search_enabled(&self) -> bool {
        self.search
            .semantic
            .unwrap_or(SEMANTIC_SEARCH_DEFAULT_ENABLED)
    }

    pub fn semantic_search_source(&self) -> &'static str {
        self.search.semantic_source.as_str()
    }

    pub fn semantic_embedding_executor(
        &self,
    ) -> &ctx_semantic_model::SemanticEmbeddingExecutorConfig {
        &self.semantic.executor
    }

    pub fn apply_persisted_semantic_search_enabled(&mut self, enabled: bool) {
        if self.search.semantic_source != SemanticSearchSource::Environment {
            self.search.semantic = Some(enabled);
            self.search.semantic_source = SemanticSearchSource::Config;
        }
    }

    pub const fn automatic_source_discovery_enabled(&self) -> bool {
        self.sources.automatic
    }

    fn apply_values(&mut self, values: &BTreeMap<String, ConfigValue>) -> Result<()> {
        let mut legacy_daemon_enabled = None;
        let mut indexing_mode = None;
        let mut semantic_executor = None;
        let mut semantic_space_id = None;
        let mut semantic_dimensions = None;
        let mut semantic_builtin_throttling = None;
        let mut provider_roots = BTreeMap::<
            String,
            (
                Option<CaptureProvider>,
                Option<PathBuf>,
                Option<String>,
                Option<ProviderRootKind>,
            ),
        >::new();
        for (key, value) in values {
            if let Some(dynamic) = key.strip_prefix("sources.roots.") {
                let Some((id, field)) = dynamic.rsplit_once('.') else {
                    bail!(
                        "provider root config key `{key}` at line {} must name a field",
                        value.line
                    );
                };
                validate_root_selector("provider root name", id)?;
                let draft = provider_roots.entry(id.to_owned()).or_default();
                match field {
                    "provider" => {
                        let provider_name = parse_non_empty_string(key, value)?;
                        let provider =
                            parse_capture_provider_name(&provider_name).with_context(|| {
                                format!(
                                    "sources.roots.{id}.provider at line {} is unknown",
                                    value.line
                                )
                            })?;
                        validate_provider_root_support(provider)?;
                        draft.0 = Some(provider);
                    }
                    "path" => {
                        let path = PathBuf::from(parse_non_empty_string(key, value)?);
                        validate_provider_root_path(&path)?;
                        draft.1 = Some(path);
                    }
                    "group" => {
                        let group = parse_non_empty_string(key, value)?;
                        validate_root_selector("source group", &group)?;
                        draft.2 = Some(group);
                    }
                    "kind" => {
                        let kind = parse_non_empty_string(key, value)?.parse().map_err(|_| {
                            anyhow::anyhow!(
                                "sources.roots.{id}.kind at line {} must be current-conversations or legacy-persistence",
                                value.line
                            )
                        })?;
                        draft.3 = Some(kind);
                    }
                    _ => bail!("unknown config key `{key}` at line {}", value.line),
                }
                continue;
            }
            match key.as_str() {
                "analytics.enabled" => {
                    self.analytics.enabled = parse_config_bool(key, value)?;
                }
                "analytics.endpoint" => {
                    self.analytics.endpoint = parse_non_empty_string(key, value)?;
                }
                "local_usage.enabled" => {
                    self.local_usage.enabled = parse_config_bool(key, value)?;
                }
                "upgrade.auto" => {
                    self.upgrade.auto = parse_upgrade_auto(value)?;
                }
                "upgrade.channel" => {
                    self.upgrade.channel = parse_non_empty_string(key, value)?;
                }
                "upgrade.interval_hours" => {
                    let hours = parse_config_u64(key, value)?;
                    self.upgrade.interval = Duration::from_secs(hours.saturating_mul(60 * 60));
                }
                "daemon.enabled" => {
                    legacy_daemon_enabled = Some(parse_config_bool(key, value)?);
                }
                "daemon.mode" => {
                    self.daemon.mode = parse_daemon_mode(value)?;
                }
                "indexing.mode" => {
                    indexing_mode = Some(parse_indexing_mode(value)?);
                }
                "indexing.memory_mb" => {
                    self.indexing.memory_mb = Some(parse_indexing_memory_mb(value)?);
                }
                "indexing.workers" => {
                    self.indexing.workers = Some(parse_indexing_workers(value)?);
                }
                "indexing.interval_minutes" => {
                    self.indexing.interval_minutes = Some(parse_indexing_interval_minutes(value)?);
                }
                "blame.enabled" => {
                    self.blame.enabled = parse_config_bool(key, value)?;
                }
                "semantic.executor" => {
                    semantic_executor = Some(parse_non_empty_string(key, value)?);
                }
                "semantic.space_id" => {
                    semantic_space_id = Some(parse_non_empty_string(key, value)?);
                }
                "semantic.dimensions" => {
                    semantic_dimensions = Some(parse_config_u64(key, value)?);
                }
                "semantic.builtin_throttling" => {
                    semantic_builtin_throttling = Some(parse_config_bool(key, value)?);
                }
                "search.semantic" => {
                    self.search.semantic = Some(parse_config_bool(key, value)?);
                    self.search.semantic_source = SemanticSearchSource::Config;
                }
                "sources.automatic" => {
                    self.sources.automatic = parse_config_bool(key, value)?;
                }
                "cloud.mode" => return Err(RemovedCloudModeConfigError.into()),
                _ => bail!("unknown config key `{key}` at line {}", value.line),
            }
        }
        self.indexing.mode = indexing_mode.unwrap_or_else(|| {
            legacy_daemon_enabled
                .map(IndexingMode::from_legacy_daemon_enabled)
                .unwrap_or(self.indexing.mode)
        });
        self.semantic.executor = parse_semantic_embedding_executor(
            semantic_executor.as_deref(),
            semantic_space_id.as_deref(),
            semantic_dimensions,
            semantic_builtin_throttling,
        )?;
        self.semantic.builtin_throttling = semantic_builtin_throttling;
        if provider_roots.len() > MAX_CONFIGURED_PROVIDER_ROOTS {
            bail!(
                "configured provider roots exceed the maximum of {MAX_CONFIGURED_PROVIDER_ROOTS}"
            );
        }
        self.provider_roots = provider_roots
            .into_iter()
            .map(|(id, (provider, path, group, kind))| {
                let provider = provider
                    .ok_or_else(|| anyhow::anyhow!("sources.roots.{id}.provider is required"))?;
                let path =
                    path.ok_or_else(|| anyhow::anyhow!("sources.roots.{id}.path is required"))?;
                validate_provider_root_kind(provider, kind)?;
                Ok((
                    id.clone(),
                    ProviderRootDefinition {
                        id,
                        provider,
                        path,
                        group,
                        kind,
                    },
                ))
            })
            .collect::<Result<_>>()?;
        for root in self.provider_roots.values_mut() {
            if let Ok(physical_path) = fs::canonicalize(&root.path) {
                validate_provider_root_path(&physical_path)?;
                root.path = physical_path;
            }
        }
        let roots = self.provider_roots.values().collect::<Vec<_>>();
        if let Some((left, right)) = roots.iter().enumerate().find_map(|(index, left)| {
            roots[index + 1..]
                .iter()
                .find(|right| {
                    left.provider == right.provider
                        && provider_paths_equivalent(&left.path, &right.path)
                })
                .map(|right| (*left, *right))
        }) {
            // Use the same physical-file identity authority as the safe editor
            // and discovery. Canonical spellings alone do not collapse hard
            // links to one provider database.
            bail!(
                "provider roots `{}` and `{}` select the same {} history root {}",
                left.id,
                right.id,
                right.provider.as_str(),
                right.path.display()
            );
        }
        if let Some((left, right)) = roots.iter().enumerate().find_map(|(index, left)| {
            roots[index + 1..]
                .iter()
                .find(|right| left.openhands_selected_histories_overlap(right))
                .map(|right| (*left, *right))
        }) {
            bail!(
                "openhands provider roots `{}` and `{}` select overlapping legacy and current history",
                left.id,
                right.id
            );
        }
        Ok(())
    }

    fn apply_env(&mut self, deprecated_controls: &DeprecatedControls) -> Result<()> {
        let analytics_config_disabled = !self.analytics.enabled;
        let analytics_enabled_override = env::var("CTX_ANALYTICS_ENABLED")
            .ok()
            .and_then(|value| parse_bool_value(&value));
        let analytics_disabled = analytics_config_disabled
            || analytics_enabled_override == Some(false)
            || deprecated_controls.disables_analytics();
        if analytics_disabled {
            self.analytics.enabled = false;
        } else if analytics_enabled_override == Some(true) {
            self.analytics.enabled = true;
        }
        if let Ok(endpoint) = env::var("CTX_ANALYTICS_ENDPOINT") {
            if !endpoint.trim().is_empty() {
                self.analytics.endpoint = endpoint;
            }
        }
        self.local_usage.enabled =
            effective_local_usage_enabled(self.local_usage.enabled, local_usage_env_override());
        let upgrade_config_disabled = self.auto_upgrade_mode() == AutoUpgradeMode::Off;
        let upgrade_env_mode = match env::var("CTX_UPGRADE_AUTO") {
            Ok(auto) if !auto.trim().is_empty() => {
                Some(parse_upgrade_auto_text("CTX_UPGRADE_AUTO", auto.trim())?)
            }
            _ => None,
        };
        if upgrade_config_disabled
            || upgrade_env_mode == Some(AutoUpgradeMode::Off)
            || deprecated_controls.disables_auto_upgrade()
        {
            self.upgrade.auto = AutoUpgradeMode::Off.as_str().to_owned();
        } else if upgrade_env_mode == Some(AutoUpgradeMode::Apply) {
            self.upgrade.auto = AutoUpgradeMode::Apply.as_str().to_owned();
        }
        if let Ok(channel) = env::var("CTX_UPGRADE_CHANNEL") {
            if !channel.trim().is_empty() {
                self.upgrade.channel = channel;
            }
        }
        if let Ok(seconds) = env::var("CTX_UPGRADE_INTERVAL_SECONDS") {
            if let Ok(seconds) = seconds.parse::<u64>() {
                self.upgrade.interval = Duration::from_secs(seconds);
            }
        }
        let indexing_config_manual = self.indexing.mode == IndexingMode::Manual;
        let daemon_enabled_override = env::var("CTX_DAEMON_ENABLED")
            .ok()
            .and_then(|value| parse_bool_value(&value));
        let daemon_disabled = indexing_config_manual
            || daemon_enabled_override == Some(false)
            || deprecated_controls.disables_daemon();
        if daemon_disabled {
            self.indexing.mode = IndexingMode::Manual;
        } else if daemon_enabled_override == Some(true)
            && self.indexing.mode != IndexingMode::Scheduled
        {
            self.indexing.mode = IndexingMode::Automatic;
        }
        if let Ok(mode) = env::var(DAEMON_MODE_ENV) {
            if !mode.trim().is_empty() {
                self.daemon.mode = parse_daemon_mode_text(DAEMON_MODE_ENV, mode.trim())?;
            }
        }
        if let Ok(memory_mb) = env::var(INDEXING_MEMORY_MB_ENV) {
            if !memory_mb.trim().is_empty() {
                self.indexing.memory_mb = Some(parse_indexing_memory_mb_text(
                    INDEXING_MEMORY_MB_ENV,
                    memory_mb.trim(),
                )?);
            }
        }
        if let Ok(workers) = env::var(INDEXING_WORKERS_ENV) {
            if !workers.trim().is_empty() {
                self.indexing.workers = Some(parse_indexing_workers_text(
                    INDEXING_WORKERS_ENV,
                    workers.trim(),
                )?);
            }
        }
        if let Ok(value) = env::var("CTX_SEARCH_SEMANTIC") {
            if let Some(enabled) = parse_bool_value(&value) {
                self.search.semantic = Some(enabled);
                self.search.semantic_source = SemanticSearchSource::Environment;
            }
        }
        Ok(())
    }

    pub fn config_path(data_root: &Path) -> PathBuf {
        data_root.join(CONFIG_FILE)
    }

    pub fn provider_root_definitions(&self) -> Vec<ProviderRootDefinition> {
        self.provider_roots.values().cloned().collect()
    }

    fn validate_provider_root_data_root(&self, data_root: &Path) -> Result<()> {
        for root in self.provider_roots.values() {
            validate_provider_source_outside_data_root(data_root, &root.path).with_context(
                || {
                    format!(
                        "configured provider root `{}` must not overlap the ctx data root",
                        root.id
                    )
                },
            )?;
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static APP_CONFIG_LOAD_COUNT: std::cell::Cell<Option<usize>> = const {
        std::cell::Cell::new(None)
    };
}

fn observe_app_config_load() {
    #[cfg(any(test, feature = "test-support"))]
    APP_CONFIG_LOAD_COUNT.with(|count| {
        if let Some(current) = count.get() {
            count.set(Some(current.saturating_add(1)));
        }
    });
}

#[cfg(any(test, feature = "test-support"))]
pub fn count_app_config_loads<T>(operation: impl FnOnce() -> T) -> (T, usize) {
    APP_CONFIG_LOAD_COUNT.with(|count| {
        let previous = count.replace(Some(0));
        assert!(
            previous.is_none(),
            "AppConfig load counters must not be nested"
        );
        let result = operation();
        let observed = count.replace(previous).unwrap_or(0);
        (result, observed)
    })
}

pub fn set_local_usage_enabled(data_root: &Path, enabled: bool) -> Result<()> {
    mutation::set_config_bool(data_root, "local_usage", "enabled", enabled)
}

pub fn read_local_usage_control(data_root: &Path) -> Result<LocalUsageControl> {
    let resolution = resolve_local_usage_control(data_root);
    let Some(control) = resolution.control() else {
        bail!("local usage configuration could not be resolved");
    };
    Ok(control)
}

pub fn resolve_local_usage_control(data_root: &Path) -> LocalUsageResolution {
    LocalUsageConfigResolver::default().resolve(data_root)
}

fn effective_local_usage_enabled(
    persisted_enabled: bool,
    environment_override: LocalUsageEnvOverride,
) -> bool {
    persisted_enabled
        && matches!(
            environment_override,
            LocalUsageEnvOverride::Unset | LocalUsageEnvOverride::Enabled
        )
}

fn local_usage_env_override() -> LocalUsageEnvOverride {
    match env::var_os("CTX_LOCAL_USAGE_ENABLED") {
        None => LocalUsageEnvOverride::Unset,
        Some(value) => match value.to_str() {
            Some("true") => LocalUsageEnvOverride::Enabled,
            Some("false") => LocalUsageEnvOverride::Disabled,
            Some(_) | None => LocalUsageEnvOverride::Invalid,
        },
    }
}

use local_usage::resolve_local_usage_config_text;

#[cfg(test)]
mod provider_root_mutation_tests;

#[cfg(test)]
mod provider_root_config_tests;

#[cfg(test)]
mod semantic_tests;

#[cfg(test)]
mod tests;

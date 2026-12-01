use super::*;
use std::{ffi::OsString, sync::MutexGuard};

const DEFAULT_CONTROL_ENV_KEYS: &[&str] = &[
    "CTX_ANALYTICS_ENABLED",
    "CTX_LOCAL_USAGE_ENABLED",
    "CTX_ANALYTICS_OFF",
    "CTX_DISABLE_ANALYTICS",
    "CTX_INSTALL_DIAGNOSTICS_OFF",
    "CTX_UPGRADE_AUTO",
    "CTX_UPGRADE_OFF",
    "CTX_DISABLE_AUTO_UPGRADE",
    "CTX_DAEMON_ENABLED",
    DAEMON_MODE_ENV,
    INDEXING_MEMORY_MB_ENV,
    INDEXING_WORKERS_ENV,
    "CTX_DAEMON_OFF",
    "CTX_DISABLE_DAEMON",
    "CTX_SEARCH_SEMANTIC",
];

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new(keys: &[&'static str]) -> Self {
        let lock = TEST_LOCAL_USAGE_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = keys
            .iter()
            .map(|&key| {
                let value = env::var_os(key);
                env::remove_var(key);
                (key, value)
            })
            .collect();
        Self { _lock: lock, saved }
    }

    fn set(&self, key: &'static str, value: &str) {
        env::set_var(key, value);
    }

    fn set_os(&self, key: &'static str, value: &OsString) {
        env::set_var(key, value);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => env::set_var(*key, value),
                None => env::remove_var(*key),
            }
        }
    }
}

fn load_config_error(contents: impl AsRef<[u8]>) -> String {
    let data_root = tempfile::tempdir().unwrap();
    fs::write(data_root.path().join(CONFIG_FILE), contents).unwrap();
    format!("{:#}", AppConfig::load(data_root.path()).unwrap_err())
}

#[test]
fn parses_day_one_config_values() {
    let values = parse_toml_subset(
        r#"
[analytics]
enabled = false

[local_usage]
enabled = false

[upgrade]
auto = "off"
channel = "beta"
interval_hours = 1

[daemon]
enabled = false
mode = "source-refresh-only"
"#,
    )
    .unwrap();
    let mut config = AppConfig::default();
    assert_eq!(
        config.analytics.endpoint,
        "https://cli.ctx.rs/functions/v1/analytics"
    );
    assert!(config.analytics.enabled);
    assert_eq!(config.upgrade.auto, AUTO_UPGRADE_DEFAULT_MODE);
    assert_eq!(config.auto_upgrade_mode(), AutoUpgradeMode::Apply);
    assert!(config.auto_upgrade_enabled());
    assert_eq!(config.search.semantic, None);
    config.apply_values(&values).unwrap();
    assert!(!config.analytics.enabled);
    assert!(!config.local_usage.enabled);
    assert_eq!(config.upgrade.auto, "off");
    assert_eq!(config.upgrade.channel, "beta");
    assert_eq!(config.upgrade.interval, Duration::from_secs(60 * 60));
    assert_eq!(config.indexing.mode, IndexingMode::Manual);
    assert_eq!(config.daemon.mode, DaemonMode::SourceRefreshOnly);
    assert_eq!(config.search.semantic, None);
}

#[test]
fn search_semantic_is_unset_when_absent() {
    let values = parse_toml_subset("[upgrade]\nauto = \"off\"\n").unwrap();
    let mut config = AppConfig::default();

    config.apply_values(&values).unwrap();

    assert_eq!(config.search.semantic, None);
}

#[test]
fn parses_search_semantic_true() {
    let values = parse_toml_subset("[search]\nsemantic = true\n").unwrap();
    let mut config = AppConfig::default();

    config.apply_values(&values).unwrap();

    assert_eq!(config.search.semantic, Some(true));
}

#[test]
fn parses_search_semantic_false() {
    let values = parse_toml_subset("[search]\nsemantic = false\n").unwrap();
    let mut config = AppConfig::default();

    config.apply_values(&values).unwrap();

    assert_eq!(config.search.semantic, Some(false));
}

#[test]
fn load_without_config_file_uses_defaults() {
    let _env_guard = EnvGuard::new(DEFAULT_CONTROL_ENV_KEYS);
    let temp = tempfile::tempdir().unwrap();

    let config = AppConfig::load(temp.path()).unwrap();

    assert!(config.analytics.enabled);
    assert!(config.local_usage.enabled);
    assert_eq!(config.upgrade.auto, AUTO_UPGRADE_DEFAULT_MODE);
    assert_eq!(config.auto_upgrade_mode(), AutoUpgradeMode::Apply);
    assert!(config.auto_upgrade_enabled());
    assert_eq!(config.upgrade.channel, "stable");
    assert_eq!(config.upgrade.interval, Duration::from_secs(24 * 60 * 60));
    assert_eq!(config.indexing.mode, IndexingMode::Automatic);
    assert!(config.blame.enabled);
    assert_eq!(config.daemon.mode, DaemonMode::Full);
    assert_eq!(config.search.semantic, None);
    assert!(!config.semantic_search_enabled());
    assert!(config.automatic_source_discovery_enabled());
    assert!(!temp.path().join(".config.mutation.lock").exists());
}

#[test]
fn empty_config_runtime_defaults_match_public_control_inventory() {
    let _env_guard = EnvGuard::new(DEFAULT_CONTROL_ENV_KEYS);
    let temp = tempfile::tempdir().unwrap();
    let config = AppConfig::load(temp.path()).unwrap();
    let contract: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/public-control-surface-v1.json"
    ))
    .unwrap();
    let released = |config_key: &str| {
        contract["controls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|control| control["config_key"] == config_key)
            .unwrap()["released_default"]["value"]
            .clone()
    };

    assert_eq!(
        released("analytics.enabled"),
        serde_json::json!(config.analytics.enabled)
    );
    assert_eq!(
        released("local_usage.enabled"),
        serde_json::json!(config.local_usage.enabled)
    );
    assert_eq!(
        released("upgrade.auto"),
        serde_json::json!(config.auto_upgrade_mode().as_str())
    );
    assert_eq!(
        released("indexing.mode"),
        serde_json::json!(config.indexing.mode.as_str())
    );
    assert_eq!(
        released("search.semantic"),
        serde_json::json!(config.semantic_search_enabled())
    );
    assert_eq!(
        released("blame.enabled"),
        serde_json::json!(config.blame.enabled)
    );
}

#[test]
fn blame_indexing_can_be_disabled_without_changing_history_or_semantic_policy() {
    let values = parse_toml_subset("[blame]\nenabled = false\n").unwrap();
    let mut config = AppConfig::default();
    config.apply_values(&values).unwrap();
    assert!(!config.blame.enabled);
    assert_eq!(config.indexing.mode, IndexingMode::Automatic);
    assert_eq!(config.search.semantic, None);
    let values = parse_toml_subset("[blame]\nenabled = true\n").unwrap();
    config.apply_values(&values).unwrap();
    assert!(config.blame.enabled);
    let values = parse_toml_subset("[blame]\nenabled = \"false\"\n").unwrap();
    assert!(config.apply_values(&values).is_err());
}

#[test]
fn legacy_config_without_runtime_control_keys_adopts_public_defaults() {
    let _env_guard = EnvGuard::new(DEFAULT_CONTROL_ENV_KEYS);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "[upgrade]\nchannel = \"stable\"\n",
    )
    .unwrap();

    let config = AppConfig::load(temp.path()).unwrap();

    assert!(config.analytics.enabled);
    assert!(config.local_usage.enabled);
    assert_eq!(config.auto_upgrade_mode(), AutoUpgradeMode::Apply);
    assert!(config.auto_upgrade_enabled());
    assert_eq!(config.indexing.mode, IndexingMode::Automatic);
    assert!(!config.semantic_search_enabled());
}

#[test]
fn explicit_auto_upgrade_opt_out_wins_over_default_and_env_enable() {
    let env_guard = EnvGuard::new(&[
        "CTX_UPGRADE_AUTO",
        "CTX_UPGRADE_OFF",
        "CTX_DISABLE_AUTO_UPGRADE",
    ]);
    let temp = tempfile::tempdir().unwrap();

    env_guard.set("CTX_UPGRADE_AUTO", "off");
    let environment_opt_out = AppConfig::load(temp.path()).unwrap();
    assert_eq!(
        environment_opt_out.auto_upgrade_mode(),
        AutoUpgradeMode::Off
    );
    assert!(!environment_opt_out.auto_upgrade_enabled());

    fs::write(temp.path().join(CONFIG_FILE), "[upgrade]\nauto = \"off\"\n").unwrap();
    env_guard.set("CTX_UPGRADE_AUTO", "apply");
    let persisted_opt_out = AppConfig::load(temp.path()).unwrap();
    assert_eq!(persisted_opt_out.auto_upgrade_mode(), AutoUpgradeMode::Off);
    assert!(!persisted_opt_out.auto_upgrade_enabled());
}

#[test]
fn explicit_daemon_opt_out_wins_over_default_and_env_enable() {
    let env_guard = EnvGuard::new(&["CTX_DAEMON_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(CONFIG_FILE), "[daemon]\nenabled = false\n").unwrap();

    let persisted = AppConfig::load(temp.path()).unwrap();
    assert_eq!(persisted.indexing.mode, IndexingMode::Manual);

    env_guard.set("CTX_DAEMON_ENABLED", "true");
    let still_persisted = AppConfig::load(temp.path()).unwrap();
    assert_eq!(still_persisted.indexing.mode, IndexingMode::Manual);

    fs::remove_file(temp.path().join(CONFIG_FILE)).unwrap();
    env_guard.set("CTX_DAEMON_ENABLED", "false");
    let environment_opt_out = AppConfig::load(temp.path()).unwrap();
    assert_eq!(environment_opt_out.indexing.mode, IndexingMode::Manual);
}

#[test]
fn canonical_indexing_mode_wins_over_legacy_daemon_enabled() {
    let _env_guard = EnvGuard::new(&["CTX_DAEMON_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "[indexing]\nmode = \"manual\"\n\n[daemon]\nenabled = true\n",
    )
    .unwrap();

    let config = AppConfig::load(temp.path()).unwrap();

    assert_eq!(config.indexing.mode, IndexingMode::Manual);
}

#[test]
fn indexing_mode_accepts_canonical_and_automatic_alias() {
    for (spelling, expected, canonical) in [
        ("auto", IndexingMode::Automatic, "auto"),
        ("automatic", IndexingMode::Automatic, "auto"),
        ("manual", IndexingMode::Manual, "manual"),
    ] {
        let values = parse_toml_subset(&format!("[indexing]\nmode = \"{spelling}\"\n")).unwrap();
        let mut config = AppConfig::default();

        config.apply_values(&values).unwrap();

        assert_eq!(config.indexing.mode, expected);
        assert_eq!(config.indexing.mode.as_str(), canonical);
    }
}

#[test]
fn indexing_mode_rejects_unknown_values() {
    let error = load_config_error("[indexing]\nmode = \"on-demand\"\n");

    assert!(error.contains("indexing.mode"), "{error}");
    assert!(error.contains("\"auto\""), "{error}");
    assert!(error.contains("manual"), "{error}");
    assert!(!error.contains("automatic"), "{error}");
}

#[test]
fn daemon_mode_has_documented_config_and_environment_contract() {
    let env_guard = EnvGuard::new(&[DAEMON_MODE_ENV]);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "[daemon]\nmode = \"source-refresh-only\"\n",
    )
    .unwrap();

    assert_eq!(
        AppConfig::load(temp.path()).unwrap().daemon.mode,
        DaemonMode::SourceRefreshOnly
    );

    env_guard.set(DAEMON_MODE_ENV, "full");
    assert_eq!(
        AppConfig::load(temp.path()).unwrap().daemon.mode,
        DaemonMode::Full
    );
}

#[test]
fn daemon_mode_rejects_unknown_config_and_environment_values() {
    let config_error = load_config_error("[daemon]\nmode = \"source-only-ish\"\n");
    assert!(config_error.contains("daemon.mode"), "{config_error}");
    assert!(
        config_error.contains("source-refresh-only"),
        "{config_error}"
    );

    let env_error = format!(
        "{:#}",
        parse_daemon_mode_text(DAEMON_MODE_ENV, "source-only-ish").unwrap_err()
    );
    assert!(env_error.contains(DAEMON_MODE_ENV), "{env_error}");
    assert!(env_error.contains("source-refresh-only"), "{env_error}");
}

#[test]
fn explicit_local_usage_opt_out_wins_over_default_and_env_enable() {
    let env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "[local_usage]\nenabled = false\n",
    )
    .unwrap();

    let persisted = AppConfig::load(temp.path()).unwrap();
    assert!(!persisted.local_usage.enabled);

    env_guard.set("CTX_LOCAL_USAGE_ENABLED", "true");
    let still_persisted = AppConfig::load(temp.path()).unwrap();
    assert!(!still_persisted.local_usage.enabled);

    fs::remove_file(temp.path().join(CONFIG_FILE)).unwrap();
    env_guard.set("CTX_LOCAL_USAGE_ENABLED", "false");
    let environment_opt_out = AppConfig::load(temp.path()).unwrap();
    assert!(!environment_opt_out.local_usage.enabled);
}

#[test]
fn local_usage_env_accepts_only_exact_documented_booleans() {
    let env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();

    for value in ["true", "false"] {
        env_guard.set("CTX_LOCAL_USAGE_ENABLED", value);
        let control = read_local_usage_control(temp.path()).unwrap();
        assert_eq!(control.effective_enabled, value == "true");
        assert_eq!(
            control.environment_override,
            if value == "true" {
                LocalUsageEnvOverride::Enabled
            } else {
                LocalUsageEnvOverride::Disabled
            }
        );
    }
    for value in ["TRUE", "1", "yes", " true ", "\"true\"", "invalid"] {
        env_guard.set("CTX_LOCAL_USAGE_ENABLED", value);
        let control = read_local_usage_control(temp.path()).unwrap();
        assert!(!control.effective_enabled, "{value}");
        assert_eq!(
            control.environment_override,
            LocalUsageEnvOverride::Invalid,
            "{value}"
        );
        assert!(!AppConfig::load(temp.path()).unwrap().local_usage.enabled);
    }
}

#[cfg(unix)]
#[test]
fn non_unicode_local_usage_env_fails_closed_without_exposing_the_value() {
    use std::os::unix::ffi::OsStringExt as _;

    let env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    env_guard.set_os(
        "CTX_LOCAL_USAGE_ENABLED",
        &OsString::from_vec(vec![b's', b'e', b'c', b'r', b'e', b't', 0xff]),
    );

    let control = read_local_usage_control(temp.path()).unwrap();
    assert!(!control.effective_enabled);
    assert_eq!(control.environment_override, LocalUsageEnvOverride::Invalid);
    assert!(!AppConfig::load(temp.path()).unwrap().local_usage.enabled);
    assert_eq!(control.environment_override.as_str(), "invalid");
}

#[test]
fn focused_local_usage_reader_distinguishes_valid_unrelated_and_local_damage() {
    let env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "unrelated malformed line\n[local_usage]\nenabled = false\n",
    )
    .unwrap();
    assert!(
        !read_local_usage_control(temp.path())
            .unwrap()
            .effective_enabled
    );
    assert_eq!(
        resolve_local_usage_control(temp.path()).config_state,
        LocalUsageConfigState::Resolved(false)
    );

    fs::write(temp.path().join(CONFIG_FILE), "unrelated malformed line\n").unwrap();
    let unresolved = resolve_local_usage_control(temp.path());
    assert_eq!(unresolved.config_state, LocalUsageConfigState::Unresolved);
    assert!(!unresolved.effective_on_startup());
    assert!(read_local_usage_control(temp.path()).is_err());

    fs::write(
        temp.path().join(CONFIG_FILE),
        "[local_usage]\nenabled = maybe\n",
    )
    .unwrap();
    assert_eq!(
        resolve_local_usage_control(temp.path()).config_state,
        LocalUsageConfigState::Malformed
    );
    assert!(read_local_usage_control(temp.path()).is_err());

    fs::write(temp.path().join(CONFIG_FILE), "unrelated malformed line\n").unwrap();
    env_guard.set("CTX_LOCAL_USAGE_ENABLED", "invalid");
    let invalid_environment = resolve_local_usage_control(temp.path());
    assert_eq!(
        invalid_environment.environment_override,
        LocalUsageEnvOverride::Invalid
    );
    assert!(!invalid_environment.effective_after(Some(true)));
}

const MALFORMED_LOCAL_USAGE_FORMS: &[(&str, &str)] = &[
    ("bare", "local_usage = true\n"),
    ("bare_without_value", "local_usage\n"),
    ("inline_table", "local_usage = { enabled = true }\n"),
    ("quoted_key", "\"local_usage\".enabled = true\n"),
    ("single_quoted_key", "'local_usage'.enabled = true\n"),
    ("quoted_dotted_key", "\"local_usage.enabled\" = true\n"),
    (
        "unicode_u_escaped_key",
        "\"local\\u005Fusage\".enabled = false\n",
    ),
    (
        "unicode_upper_u_escaped_key",
        "\"\\U0000006Cocal_usage\".enabled = false\n",
    ),
    (
        "unicode_escaped_dotted_key",
        "\"local\\u005Fusage.enabled\" = false\n",
    ),
    ("quoted_leaf", "local_usage.\"enabled\" = true\n"),
    ("quoted_table", "[\"local_usage\"]\nenabled = true\n"),
    (
        "unicode_escaped_table",
        "[\"local\\u005Fusage\"]\nenabled = false\n",
    ),
    (
        "unicode_escaped_table_path",
        "[\"\\U0000006Cocal_usage\".nested]\nvalue = false\n",
    ),
    ("single_quoted_table", "['local_usage']\nenabled = true\n"),
    (
        "owned_prefix_before_malformed_escape",
        "\"local\\u005Fusage.\\uZZZZ\" = false\n",
    ),
    (
        "owned_key_before_malformed_escape",
        "\"local\\u005Fusage\\q\" = false\n",
    ),
    ("spaced_dotted_key", "local_usage . enabled = true\n"),
    (
        "nested_local_usage_table",
        "[local_usage.enabled]\nvalue = true\n",
    ),
    ("array_table", "[[local_usage]]\nenabled = true\n"),
    ("duplicate_empty_tables", "[local_usage]\n[local_usage]\n"),
    (
        "duplicate_table",
        "[local_usage]\nenabled = true\n[local_usage]\n",
    ),
    (
        "separated_duplicate_table",
        "[local_usage]\n[analytics]\nenabled = true\n[local_usage]\nenabled = true\n",
    ),
];

#[test]
fn malformed_local_usage_owned_forms_disable_on_startup() {
    let _env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();

    for (name, text) in MALFORMED_LOCAL_USAGE_FORMS {
        fs::write(temp.path().join(CONFIG_FILE), text).unwrap();
        let resolution = resolve_local_usage_control(temp.path());
        assert_eq!(
            resolution.config_state,
            LocalUsageConfigState::Malformed,
            "{name}"
        );
        assert!(!resolution.effective_on_startup(), "{name}");
    }
}

#[test]
fn malformed_local_usage_owned_refresh_disables_a_valid_enabled_state() {
    let _env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    let mut resolver = LocalUsageConfigResolver::default();

    for (name, text) in MALFORMED_LOCAL_USAGE_FORMS {
        fs::write(&path, "[local_usage]\nenabled = true\n").unwrap();
        let enabled = resolver.resolve(temp.path());
        assert_eq!(
            enabled.config_state,
            LocalUsageConfigState::Resolved(true),
            "{name}"
        );
        assert!(enabled.effective_after(Some(false)), "{name}");

        fs::write(&path, text).unwrap();
        let malformed = resolver.resolve(temp.path());
        assert_eq!(
            malformed.config_state,
            LocalUsageConfigState::Malformed,
            "{name}"
        );
        assert!(!malformed.effective_after(Some(true)), "{name}");
    }
}

#[test]
fn unrelated_config_failure_still_retains_the_previous_refresh_state() {
    let _env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    let mut resolver = LocalUsageConfigResolver::default();

    fs::write(&path, "[local_usage]\nenabled = true\n").unwrap();
    assert!(resolver.resolve(temp.path()).effective_on_startup());

    for (name, text) in [
        ("ordinary", "unrelated malformed line\n"),
        (
            "escaped_unrelated_key",
            "\"analytics\\u005Fendpoint\" = \"broken\"\n",
        ),
        (
            "escaped_unrelated_table",
            "[\"ana\\u006Cytics\"]\nunknown = true\n",
        ),
        (
            "malformed_escape_before_ownership",
            "\"local\\uZZZZ_usage\" = true\n",
        ),
    ] {
        fs::write(&path, text).unwrap();
        let unresolved = resolver.resolve(temp.path());
        assert_eq!(
            unresolved.config_state,
            LocalUsageConfigState::Unresolved,
            "{name}"
        );
        assert!(unresolved.effective_after(Some(true)), "{name}");
    }
}

#[test]
fn deprecated_opt_outs_keep_historical_truthiness_and_win_over_enabling() {
    const KEYS: &[&str] = &[
        "CTX_ANALYTICS_ENABLED",
        "CTX_ANALYTICS_OFF",
        "CTX_DISABLE_ANALYTICS",
        "CTX_INSTALL_DIAGNOSTICS_OFF",
        "CTX_DAEMON_ENABLED",
        "CTX_DAEMON_OFF",
        "CTX_DISABLE_DAEMON",
        "CTX_UPGRADE_AUTO",
        "CTX_UPGRADE_OFF",
        "CTX_DISABLE_AUTO_UPGRADE",
    ];
    let env_guard = EnvGuard::new(KEYS);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "[analytics]\nenabled = true\n[daemon]\nenabled = true\n[upgrade]\nauto = \"apply\"\n",
    )
    .unwrap();
    env_guard.set("CTX_ANALYTICS_ENABLED", "true");
    env_guard.set("CTX_DAEMON_ENABLED", "true");
    env_guard.set("CTX_UPGRADE_AUTO", "apply");

    for key in &KEYS[1..] {
        if !matches!(
            *key,
            "CTX_DAEMON_ENABLED" | "CTX_UPGRADE_AUTO" | "CTX_DAEMON_OFF"
        ) {
            env_guard.set(key, " false ");
        }
    }
    env_guard.set("CTX_DAEMON_OFF", "0");
    let inactive = AppConfig::load(temp.path()).unwrap();
    assert!(inactive.analytics.enabled);
    assert_eq!(inactive.indexing.mode, IndexingMode::Automatic);
    assert_eq!(inactive.upgrade.auto, "apply");

    env_guard.set("CTX_INSTALL_DIAGNOSTICS_OFF", "yes");
    env_guard.set("CTX_DISABLE_DAEMON", "anything");
    env_guard.set("CTX_UPGRADE_OFF", "ON");
    let active = AppConfig::load(temp.path()).unwrap();
    assert!(!active.analytics.enabled);
    assert_eq!(active.indexing.mode, IndexingMode::Manual);
    assert_eq!(active.upgrade.auto, "off");
}

#[test]
fn load_valid_config_file_applies_values() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        r#"
[analytics]
enabled = false
endpoint = "file:///tmp/ctx-analytics.jsonl"

[upgrade]
auto = "off"
channel = "beta"
interval_hours = 2

[daemon]
enabled = false
"#,
    )
    .unwrap();

    let config = AppConfig::load(temp.path()).unwrap();

    assert!(!config.analytics.enabled);
    assert_eq!(config.analytics.endpoint, "file:///tmp/ctx-analytics.jsonl");
    assert_eq!(config.upgrade.auto, "off");
    assert_eq!(config.upgrade.channel, "beta");
    assert_eq!(config.upgrade.interval, Duration::from_secs(2 * 60 * 60));
    assert_eq!(config.indexing.mode, IndexingMode::Manual);
}

#[test]
fn retired_upgrade_fake_ip_control_is_migrated_from_released_forms() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    for (name, original) in [
        (
            "table true",
            "# retained before\n[upgrade]\nallow_rfc2544_fake_ip = true # retired\nchannel = \"beta\"\n# retained after\n",
        ),
        (
            "table false",
            "[upgrade]\nchannel = \"beta\"\nallow_rfc2544_fake_ip = false\n",
        ),
        (
            "dotted true",
            "upgrade.allow_rfc2544_fake_ip = true\nupgrade.channel = \"beta\"\n",
        ),
        (
            "dotted false",
            "upgrade.allow_rfc2544_fake_ip = false\nupgrade.channel = \"beta\"\n",
        ),
        (
            "table CRLF",
            "[upgrade]\r\nallow_rfc2544_fake_ip = true\r\nchannel = \"beta\"\r\n",
        ),
    ] {
        fs::write(&path, original).unwrap();

        let config = AppConfig::load(temp.path()).unwrap();
        assert_eq!(config.upgrade.channel, "beta", "{name}");
        let migrated = fs::read_to_string(&path).unwrap();
        assert!(!migrated.contains("allow_rfc2544_fake_ip"), "{name}");
        assert!(migrated.contains("channel = \"beta\""), "{name}");
        if name == "table true" {
            assert!(migrated.contains("# retained before"));
            assert!(migrated.contains("# retained after"));
            assert!(migrated.contains("[upgrade]"));
        }
        if name == "table CRLF" {
            assert_eq!(migrated, "[upgrade]\r\nchannel = \"beta\"\r\n");
        }

        AppConfig::load(temp.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), migrated, "{name}");
    }
}

#[test]
fn retired_upgrade_fake_ip_migration_accepts_existing_subset_string_syntax() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    let original = concat!(
        "[analytics]\n",
        "endpoint = \"C:\\ctx\\telemetry.jsonl\"\n",
        "[upgrade]\n",
        "allow_rfc2544_fake_ip = true\n",
        "channel = \"stable\"\n",
    );
    fs::write(&path, original).unwrap();

    let config = AppConfig::load(temp.path()).unwrap();

    assert_eq!(config.analytics.endpoint, r"C:\ctx\telemetry.jsonl");
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        concat!(
            "[analytics]\n",
            "endpoint = \"C:\\ctx\\telemetry.jsonl\"\n",
            "[upgrade]\n",
            "channel = \"stable\"\n",
        )
    );
}

#[test]
fn retired_upgrade_fake_ip_control_removes_wrong_type_without_bricking_load() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    fs::write(
        &path,
        "[upgrade]\nallow_rfc2544_fake_ip = \"obsolete\"\nchannel = \"stable\"\n",
    )
    .unwrap();

    AppConfig::load(temp.path()).unwrap();

    let migrated = fs::read_to_string(path).unwrap();
    assert!(!migrated.contains("allow_rfc2544_fake_ip"));
    assert!(migrated.contains("channel = \"stable\""));
}

#[test]
fn retired_upgrade_fake_ip_migration_ignores_comments_strings_and_quoted_literal_keys() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    let benign = "# allow_rfc2544_fake_ip = true\n[upgrade]\nchannel = \"allow_rfc2544_fake_ip\"\n";
    fs::write(&path, benign).unwrap();
    AppConfig::load(temp.path()).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), benign);

    let quoted = "\"upgrade.allow_rfc2544_fake_ip\" = true\n";
    fs::write(&path, quoted).unwrap();
    let error = AppConfig::load(temp.path()).unwrap_err();
    assert!(
        format!("{error:#}").contains("upgrade.allow_rfc2544_fake_ip"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), quoted);
}

#[test]
fn retired_upgrade_fake_ip_migration_preserves_invalid_original_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    let original = "[upgrade]\nallow_rfc2544_fake_ip = true\nunrelated_unknown = true\n";
    fs::write(&path, original).unwrap();

    let error = AppConfig::load(temp.path()).unwrap_err();

    assert!(format!("{error:#}").contains("upgrade.unrelated_unknown"));
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

#[test]
fn local_usage_resolution_and_config_mutation_migrate_retired_upgrade_control() {
    let _env_guard = EnvGuard::new(&["CTX_LOCAL_USAGE_ENABLED", "CTX_SEARCH_SEMANTIC"]);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    fs::write(
        &path,
        "[local_usage]\nenabled = true\n[upgrade]\nallow_rfc2544_fake_ip = true\n",
    )
    .unwrap();

    let mut resolver = LocalUsageConfigResolver::default();
    let resolution = resolver.resolve(temp.path());
    assert_eq!(
        resolution.config_state,
        LocalUsageConfigState::Resolved(true)
    );
    assert!(!fs::read_to_string(&path)
        .unwrap()
        .contains("allow_rfc2544_fake_ip"));

    fs::write(
        &path,
        "[upgrade]\nallow_rfc2544_fake_ip = false\n[search]\nsemantic = false\n",
    )
    .unwrap();
    set_semantic_search_enabled(temp.path(), true).unwrap();
    let updated = fs::read_to_string(path).unwrap();
    assert!(!updated.contains("allow_rfc2544_fake_ip"));
    assert!(updated.contains("semantic = true"));
}

#[test]
fn config_rejects_upgrade_metadata_authority_substitution() {
    let values = parse_toml_subset(
        "[upgrade]\nfunctions_base = \"file:///attacker/ctx-release-metadata.env\"\n",
    )
    .unwrap();
    let error = AppConfig::default().apply_values(&values).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("unknown config key `upgrade.functions_base`"),
        "{error:#}"
    );
}

#[test]
fn daemon_enablement_updates_write_canonical_indexing_mode_and_remove_legacy_key() {
    let _env_guard = EnvGuard::new(DEFAULT_CONTROL_ENV_KEYS);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "# retained\n[daemon]\nenabled = true\nmode = \"full\"\n",
    )
    .unwrap();

    set_daemon_enabled(temp.path(), false).unwrap();
    let disabled = AppConfig::load(temp.path()).unwrap();
    assert_eq!(disabled.indexing.mode, IndexingMode::Manual);
    let text = fs::read_to_string(temp.path().join(CONFIG_FILE)).unwrap();
    assert!(text.contains("[indexing]"));
    assert!(text.contains("mode = \"manual\""));
    assert!(!text.contains("enabled = false"));
    assert!(!text.contains("enabled = true"));
    assert!(text.contains("# retained"));
    assert!(text.contains("mode = \"full\""));

    set_daemon_enabled(temp.path(), true).unwrap();
    let enabled = AppConfig::load(temp.path()).unwrap();
    assert_eq!(enabled.indexing.mode, IndexingMode::Automatic);
    let text = fs::read_to_string(temp.path().join(CONFIG_FILE)).unwrap();
    assert!(text.contains("mode = \"auto\""));
    assert!(!text.contains("automatic"));
    assert!(!text.contains("enabled = true"));
}

#[test]
fn set_semantic_search_enabled_is_durable_preserving_and_idempotent() {
    let _env_guard = EnvGuard::new(&["CTX_SEARCH_SEMANTIC"]);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    let original =
        "# retained comment\n[analytics]\nenabled = false\n\n[search]\nsemantic = false\n";
    fs::write(&path, original).unwrap();

    set_semantic_search_enabled(temp.path(), true).unwrap();
    let enabled = AppConfig::load(temp.path()).unwrap();
    assert!(enabled.semantic_search_enabled());
    let once = fs::read_to_string(&path).unwrap();
    assert!(once.starts_with("# retained comment\n[analytics]\nenabled = false\n"));
    assert!(once.contains("[search]\nsemantic = true\n"));

    set_semantic_search_enabled(temp.path(), true).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), once);
}

#[test]
fn set_auto_upgrade_mode_is_preserving_private_and_idempotent() {
    let _env_guard = EnvGuard::new(DEFAULT_CONTROL_ENV_KEYS);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(CONFIG_FILE);
    fs::write(
        &path,
        "# retained comment\n[analytics]\nenabled = false\n\n[upgrade]\nauto = \"off\"\nchannel = \"beta\"\n",
    )
    .unwrap();

    set_auto_upgrade_mode(temp.path(), AutoUpgradeMode::Apply).unwrap();
    let once = fs::read_to_string(&path).unwrap();
    assert!(once.starts_with("# retained comment\n[analytics]\nenabled = false\n"));
    assert_eq!(once.matches("[upgrade]").count(), 1);
    assert_eq!(once.matches("auto = \"apply\"").count(), 1);
    assert!(once.contains("channel = \"beta\""));
    assert_eq!(
        AppConfig::load(temp.path()).unwrap().auto_upgrade_mode(),
        AutoUpgradeMode::Apply
    );

    set_auto_upgrade_mode(temp.path(), AutoUpgradeMode::Apply).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), once);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn concurrent_owned_mutations_preserve_every_independent_update() {
    let _env_guard = EnvGuard::new(DEFAULT_CONTROL_ENV_KEYS);
    let data_root = tempfile::tempdir().unwrap();
    let provider_parent = tempfile::tempdir().unwrap();
    let provider_root = provider_parent.path().join("claude-work");
    fs::create_dir(&provider_root).unwrap();
    fs::write(
        data_root.path().join(CONFIG_FILE),
        "# retained across transactions\n[analytics]\nenabled = false\n",
    )
    .unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
    let data_root_path = data_root.path();
    let provider_root_path = provider_root.as_path();

    std::thread::scope(|scope| {
        let semantic_barrier = barrier.clone();
        let semantic = scope.spawn(move || {
            semantic_barrier.wait();
            set_semantic_search_enabled(data_root_path, true)
        });
        let indexing_barrier = barrier.clone();
        let indexing = scope.spawn(move || {
            indexing_barrier.wait();
            set_daemon_enabled(data_root_path, false)
        });
        let upgrade_barrier = barrier.clone();
        let upgrade = scope.spawn(move || {
            upgrade_barrier.wait();
            set_auto_upgrade_mode(data_root_path, AutoUpgradeMode::Off)
        });
        let provider_barrier = barrier.clone();
        let provider = scope.spawn(move || {
            provider_barrier.wait();
            add_claude_root(
                data_root_path,
                "work",
                provider_root_path,
                Some("team"),
                false,
            )
        });

        barrier.wait();
        semantic.join().unwrap().unwrap();
        indexing.join().unwrap().unwrap();
        upgrade.join().unwrap().unwrap();
        provider.join().unwrap().unwrap();
    });

    let config = AppConfig::load(data_root.path()).unwrap();
    assert!(config.semantic_search_enabled());
    assert_eq!(config.indexing.mode, IndexingMode::Manual);
    assert_eq!(config.auto_upgrade_mode(), AutoUpgradeMode::Off);
    assert_eq!(
        config.provider_roots["work"].path,
        fs::canonicalize(provider_root).unwrap()
    );
    assert_eq!(config.provider_roots["work"].group.as_deref(), Some("team"));
    assert!(fs::read_to_string(data_root.path().join(CONFIG_FILE))
        .unwrap()
        .contains("# retained across transactions"));
}

#[cfg(unix)]
#[test]
fn config_loading_and_mutation_reject_symlink_targets_without_touching_them() {
    use std::os::unix::fs::symlink;

    let data_root = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), "[upgrade]\nauto = \"off\"\n").unwrap();
    symlink(outside.path(), data_root.path().join(CONFIG_FILE)).unwrap();

    assert!(AppConfig::load(data_root.path()).is_err());
    assert!(set_auto_upgrade_mode(data_root.path(), AutoUpgradeMode::Apply).is_err());
    assert_eq!(
        fs::read_to_string(outside.path()).unwrap(),
        "[upgrade]\nauto = \"off\"\n"
    );
}

#[test]
fn default_config_is_not_written_for_implicit_defaults() {
    let temp = tempfile::tempdir().unwrap();
    write_default_config(temp.path()).unwrap();

    assert!(!temp.path().join(CONFIG_FILE).exists());
}

#[test]
fn invalid_scalar_values_and_unknown_keys_report_the_owned_field() {
    for (name, contents, expected) in [
        (
            "analytics boolean",
            "[analytics]\nenabled = flase\n",
            ["analytics.enabled", "boolean"],
        ),
        (
            "semantic boolean",
            "[search]\nsemantic = maybe\n",
            ["search.semantic", "boolean"],
        ),
        (
            "upgrade mode",
            "[upgrade]\nauto = \"offf\"\n",
            ["upgrade.auto", "\"apply\" or \"off\""],
        ),
        (
            "unquoted upgrade mode",
            "[upgrade]\nauto = offf\n",
            ["upgrade.auto", "quoted string"],
        ),
        (
            "upgrade interval",
            "[upgrade]\ninterval_hours = nope\n",
            ["upgrade.interval_hours", "unsigned integer"],
        ),
        (
            "analytics key",
            "[analytics]\nenabld = false\n",
            ["unknown config key", "analytics.enabld"],
        ),
        (
            "search key",
            "[search]\nsemantics = true\n",
            ["unknown config key", "search.semantics"],
        ),
    ] {
        let error = load_config_error(contents);
        for fragment in expected {
            assert!(error.contains(fragment), "{name}: {error}");
        }
    }
}

#[test]
fn env_overrides_search_semantic_config() {
    let env_guard = EnvGuard::new(&["CTX_SEARCH_SEMANTIC"]);
    let temp = tempfile::tempdir().unwrap();

    fs::write(
        temp.path().join(CONFIG_FILE),
        "[search]\nsemantic = false\n",
    )
    .unwrap();
    env_guard.set("CTX_SEARCH_SEMANTIC", "true");
    let config = AppConfig::load(temp.path()).unwrap();
    assert_eq!(config.search.semantic, Some(true));
    assert_eq!(config.semantic_search_source(), "environment");

    fs::write(temp.path().join(CONFIG_FILE), "[search]\nsemantic = true\n").unwrap();
    env_guard.set("CTX_SEARCH_SEMANTIC", "false");
    let config = AppConfig::load(temp.path()).unwrap();
    assert_eq!(config.search.semantic, Some(false));
    assert_eq!(config.semantic_search_source(), "environment");
}

#[test]
fn analytics_config_opt_out_wins_over_env_enable_and_endpoint() {
    let env_guard = EnvGuard::new(&["CTX_ANALYTICS_ENABLED", "CTX_ANALYTICS_ENDPOINT"]);
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        "[analytics]\nenabled = false\n",
    )
    .unwrap();
    env_guard.set("CTX_ANALYTICS_ENABLED", "true");
    env_guard.set("CTX_ANALYTICS_ENDPOINT", "https://example.test/analytics");

    let config = AppConfig::load(temp.path()).unwrap();

    assert!(!config.analytics.enabled);
    assert_eq!(config.analytics.endpoint, "https://example.test/analytics");
}

#[test]
fn analytics_enabled_false_is_an_env_opt_out() {
    let env_guard = EnvGuard::new(&["CTX_ANALYTICS_ENABLED"]);
    let temp = tempfile::tempdir().unwrap();
    env_guard.set("CTX_ANALYTICS_ENABLED", "false");

    let config = AppConfig::load(temp.path()).unwrap();

    assert!(!config.analytics.enabled);
}

#[test]
fn rejects_malformed_config_lines() {
    let error = parse_toml_subset("[upgrade]\nthis is not valid\n").unwrap_err();
    let error = error.to_string();

    assert!(error.contains("invalid config line 2"), "{error}");
}

#[test]
fn parses_multiple_named_provider_roots_and_global_automatic_disable() {
    let temp = tempfile::tempdir().unwrap();
    let claude_home = tempfile::tempdir().unwrap();
    let codex_home = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        format!(
            r#"
[sources]
automatic = false

[sources.roots.claude-personal]
provider = "claude"
path = {:?}
group = "personal"

[sources.roots.codex-work]
provider = "codex"
path = {:?}
group = "work"
"#,
            claude_home.path().display().to_string(),
            codex_home.path().display().to_string(),
        ),
    )
    .unwrap();

    let config = AppConfig::load(temp.path()).unwrap();
    assert!(!config.automatic_source_discovery_enabled());
    assert_eq!(
        config
            .provider_root_definitions()
            .into_iter()
            .map(|root| (root.id, root.provider, root.path, root.group))
            .collect::<Vec<_>>(),
        vec![
            (
                "claude-personal".to_owned(),
                CaptureProvider::Claude,
                fs::canonicalize(claude_home.path()).unwrap(),
                Some("personal".to_owned()),
            ),
            (
                "codex-work".to_owned(),
                CaptureProvider::Codex,
                fs::canonicalize(codex_home.path()).unwrap(),
                Some("work".to_owned()),
            ),
        ]
    );
}

#[test]
fn config_load_rejects_claude_home_and_projects_child_pair() {
    let temp = tempfile::tempdir().unwrap();
    let provider_parent = tempfile::tempdir().unwrap();
    let claude_home = provider_parent.path().join(".claude");
    let claude_projects = claude_home.join("projects");
    fs::create_dir_all(&claude_projects).unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        format!(
            r#"[sources.roots.claude-home]
provider = "claude"
path = {:?}

[sources.roots.claude-projects]
provider = "claude"
path = {:?}
"#,
            claude_home.display().to_string(),
            claude_projects.display().to_string(),
        ),
    )
    .unwrap();

    let error = format!("{:#}", AppConfig::load(temp.path()).unwrap_err());
    assert!(
        error.contains("select the same claude history root"),
        "{error}"
    );
}

#[test]
fn hand_edited_provider_roots_accept_the_cli_provider_vocabulary() {
    use ctx_history_capture_model::ProviderRootKind;
    use ctx_history_source_discovery::{configured_root_capabilities, ConfiguredRootPathKind};

    for capability in configured_root_capabilities()
        .iter()
        .filter(|capability| capability.state.is_enabled())
    {
        let provider_parent = tempfile::tempdir().unwrap();
        let provider_root = provider_parent.path().join("history");
        match capability
            .state
            .expected_path_kind()
            .expect("enabled configured-root capability must declare its path kind")
        {
            ConfiguredRootPathKind::Directory => fs::create_dir(&provider_root).unwrap(),
            ConfiguredRootPathKind::File => fs::write(&provider_root, b"history").unwrap(),
        }
        let spec = ctx_history_core::provider_cli_spec(capability.provider)
            .expect("configured-root provider must have a public CLI vocabulary entry");
        let names = std::iter::once(spec.cli_name)
            .chain(std::iter::once(spec.provider.as_str()))
            .chain(spec.aliases.iter().copied())
            .collect::<std::collections::BTreeSet<_>>();

        for name in names {
            let data_root = tempfile::tempdir().unwrap();
            let kind = (capability.provider == CaptureProvider::OpenHands)
                .then_some(ProviderRootKind::OpenHandsCurrentConversations)
                .map(|kind| format!("kind = {:?}\n", kind.as_str()))
                .unwrap_or_default();
            fs::write(
                data_root.path().join(CONFIG_FILE),
                format!(
                    "[sources.roots.work]\nprovider = {name:?}\npath = {:?}\n{kind}",
                    provider_root.display().to_string(),
                ),
            )
            .unwrap();

            let config = AppConfig::load(data_root.path()).unwrap_or_else(|error| {
                panic!(
                    "configured-root provider name {name:?} did not match the CLI vocabulary: {error:#}"
                )
            });
            assert_eq!(
                config.provider_roots["work"].provider, capability.provider,
                "configured-root provider name {name:?} resolved differently from the CLI"
            );
        }
    }
}

#[test]
fn hand_edited_provider_roots_reject_invalid_provider_names() {
    let provider_root = tempfile::tempdir().unwrap();
    for name in ["grokbuild", "Grok-Build", "grok build", "not-a-provider"] {
        let data_root = tempfile::tempdir().unwrap();
        fs::write(
            data_root.path().join(CONFIG_FILE),
            format!(
                "[sources.roots.work]\nprovider = {name:?}\npath = {:?}\n",
                provider_root.path().display().to_string(),
            ),
        )
        .unwrap();

        let error = format!("{:#}", AppConfig::load(data_root.path()).unwrap_err());
        assert!(
            error.contains("sources.roots.work.provider at line 2 is unknown"),
            "{name:?} produced an unexpected error: {error}"
        );
    }
}

#[test]
fn rejects_invalid_provider_root_config_as_one_atomic_config() {
    let provider_home = tempfile::tempdir().unwrap();
    let provider_path = provider_home.path().display().to_string();
    let oversized_path = provider_home
        .path()
        .join("x".repeat(ctx_history_capture_model::MAX_PROVIDER_ROOT_ENCODED_PATH_BYTES + 1));
    let cases = [
        (
            format!(
                "[sources.roots.work]\nprovider = \"nanoclaw\"\npath = {:?}\n",
                provider_path
            ),
            "configured history roots are not enabled for nanoclaw",
        ),
        (
            "[sources.roots.work]\nprovider = \"claude\"\npath = \"relative\"\n".to_owned(),
            "normalized absolute UTF-8 path",
        ),
        (
            format!(
                "[sources.roots.work]\nprovider = \"claude\"\npath = {:?}\n",
                oversized_path.display().to_string()
            ),
            "encoded path limit",
        ),
        (
            format!(
                "[sources.roots.bad.name]\nprovider = \"claude\"\npath = {:?}\n",
                provider_path
            ),
            "provider root name",
        ),
        (
            "[search]\ndefault_group = \"work\"\n".to_owned(),
            "unknown config key",
        ),
        (
            format!(
                "[sources.roots.work]\nprovider = \"claude\"\npath = {:?}\nscope = \"work\"\n",
                provider_path
            ),
            "unknown config key `sources.roots.work.scope`",
        ),
    ];
    for (text, expected) in cases {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(CONFIG_FILE), text).unwrap();
        let error = format!("{:#}", AppConfig::load(temp.path()).unwrap_err());
        assert!(error.contains(expected), "{error}");
    }

    let temp = tempfile::tempdir().unwrap();
    let duplicate_home = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join(CONFIG_FILE),
        format!(
            "[sources.roots.first]\nprovider = \"claude\"\npath = {:?}\n\n[sources.roots.second]\nprovider = \"claude\"\npath = {:?}\n",
            duplicate_home.path().display().to_string(),
            duplicate_home.path().display().to_string()
        ),
    )
    .unwrap();
    let error = format!("{:#}", AppConfig::load(temp.path()).unwrap_err());
    assert!(
        error.contains("select the same claude history root"),
        "{error}"
    );
}

#[test]
fn hand_edited_provider_roots_reject_data_root_overlap() {
    for relationship in ["equal", "ancestor", "descendant"] {
        let fixture = tempfile::tempdir().unwrap();
        let data_root = fixture.path().join("ctx-data");
        fs::create_dir(&data_root).unwrap();
        let provider_root = match relationship {
            "equal" => data_root.clone(),
            "ancestor" => fixture.path().to_path_buf(),
            "descendant" => {
                let nested = data_root.join("provider-home");
                fs::create_dir(&nested).unwrap();
                nested
            }
            _ => unreachable!(),
        };
        fs::write(
            data_root.join(CONFIG_FILE),
            format!(
                "[sources.roots.work]\nprovider = \"claude\"\npath = {:?}\n",
                provider_root.display().to_string()
            ),
        )
        .unwrap();

        let error = format!("{:#}", AppConfig::load(&data_root).unwrap_err());
        assert!(
            error.contains("must not overlap the ctx data root"),
            "{error}"
        );
    }
}

#[cfg(unix)]
#[test]
fn hand_edited_provider_root_symlink_is_canonicalized() {
    use std::os::unix::fs::symlink;

    let data_root = tempfile::tempdir().unwrap();
    let provider_parent = tempfile::tempdir().unwrap();
    let home = provider_parent.path().join("claude-home");
    let alias = provider_parent.path().join("alias");
    fs::create_dir(&home).unwrap();
    symlink(&home, &alias).unwrap();
    fs::write(
        data_root.path().join(CONFIG_FILE),
        format!(
            "[sources.roots.personal]\nprovider = \"claude\"\npath = {:?}\ngroup = \"personal\"\n",
            alias.display().to_string(),
        ),
    )
    .unwrap();

    let config = AppConfig::load(data_root.path()).unwrap();
    assert_eq!(
        config.provider_roots["personal"].path,
        fs::canonicalize(home).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn hand_edited_provider_roots_reject_distinct_symlinks_to_one_physical_home() {
    use std::os::unix::fs::symlink;

    let data_root = tempfile::tempdir().unwrap();
    let provider_parent = tempfile::tempdir().unwrap();
    let home = provider_parent.path().join("claude-home");
    let first = provider_parent.path().join("first-alias");
    let second = provider_parent.path().join("second-alias");
    fs::create_dir(&home).unwrap();
    symlink(&home, &first).unwrap();
    symlink(&home, &second).unwrap();
    fs::write(
        data_root.path().join(CONFIG_FILE),
        format!(
            "[sources.roots.first]\nprovider = \"claude\"\npath = {:?}\n\n[sources.roots.second]\nprovider = \"claude\"\npath = {:?}\n",
            first.display().to_string(),
            second.display().to_string(),
        ),
    )
    .unwrap();

    let error = format!("{:#}", AppConfig::load(data_root.path()).unwrap_err());
    assert!(
        error.contains("select the same claude history root"),
        "{error}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn hand_edited_file_roots_reject_hard_links_to_one_physical_database() {
    let data_root = tempfile::tempdir().unwrap();
    let provider_parent = tempfile::tempdir().unwrap();
    let database = provider_parent.path().join("opencode.db");
    let alias = provider_parent.path().join("opencode-alias.db");
    fs::write(&database, b"provider database").unwrap();
    fs::hard_link(&database, &alias).unwrap();
    fs::write(
        data_root.path().join(CONFIG_FILE),
        format!(
            "[sources.roots.first]\nprovider = \"opencode\"\npath = {:?}\n\n[sources.roots.second]\nprovider = \"opencode\"\npath = {:?}\n",
            database.display().to_string(),
            alias.display().to_string(),
        ),
    )
    .unwrap();

    let error = format!("{:#}", AppConfig::load(data_root.path()).unwrap_err());
    assert!(
        error.contains("select the same opencode history root"),
        "{error}"
    );
    assert!(error.contains("`first` and `second`"), "{error}");
}

#[test]
fn hand_edited_distinct_directory_roots_remain_independent() {
    let data_root = tempfile::tempdir().unwrap();
    let provider_parent = tempfile::tempdir().unwrap();
    let first = provider_parent.path().join("claude-first");
    let second = provider_parent.path().join("claude-second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    fs::write(
        data_root.path().join(CONFIG_FILE),
        format!(
            "[sources.roots.first]\nprovider = \"claude\"\npath = {:?}\n\n[sources.roots.second]\nprovider = \"claude\"\npath = {:?}\n",
            first.display().to_string(),
            second.display().to_string(),
        ),
    )
    .unwrap();

    let config = AppConfig::load(data_root.path()).unwrap();
    assert_eq!(config.provider_roots.len(), 2);
}

use assert_cmd::Command;
use serde_json::Value;
use std::{
    fs, io,
    ops::Deref,
    path::{Path, PathBuf},
    process::Child,
    thread,
    time::{Duration, Instant},
};
use tempfile::{Builder, TempDir, TempPath};

pub(super) const PERSISTENT_DAEMON_TEST_ROOT_MARKER: &str = ".ctx-test-owned-daemon";
const BOUND_CTX_BINARY_TEST_ROOT_MARKER: &str = ".ctx-test-bound-binary";
const READY_CTX_BINARY_TEST_ROOT_MARKER: &str = ".ctx-test-copy-ready";

#[cfg(not(ctx_cli_bazel_test))]
static TRACKED_TEMP_DIRS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(not(ctx_cli_bazel_test))]
fn track_tempdir(path: &Path) {
    let mut tracked = TRACKED_TEMP_DIRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tracked.retain(|entry| entry.exists());
    tracked.push(path.to_path_buf());
}

#[cfg(not(ctx_cli_bazel_test))]
fn cleanup_tracked_tempdirs(extra: Option<&Path>) {
    let mut paths = {
        let mut tracked = TRACKED_TEMP_DIRS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *tracked)
    };
    if let Some(extra) = extra {
        if !paths.iter().any(|path| path == extra) {
            paths.push(extra.to_path_buf());
        }
    }
    for path in paths {
        remove_tempdir_best_effort(&path);
    }
}

#[cfg(not(ctx_cli_bazel_test))]
fn remove_tempdir_best_effort(path: &Path) {
    if !path.exists() {
        return;
    }
    #[cfg(unix)]
    make_tree_writable_best_effort(path);
    let _ = fs::remove_dir_all(path);
}

#[cfg(all(not(ctx_cli_bazel_test), unix))]
fn make_tree_writable_best_effort(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if entry_path.is_dir() && !entry_path.is_symlink() {
            make_tree_writable_best_effort(&entry_path);
        }
    }
}

pub(crate) fn tempdir() -> TempDir {
    let temp_root = fs::canonicalize(std::env::temp_dir())
        .expect("system temporary directory should be canonicalizable");
    let temp = Builder::new()
        .prefix("ctx-search-mvp-")
        .tempdir_in(temp_root)
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(not(ctx_cli_bazel_test))]
    track_tempdir(temp.path());
    temp
}

/// Bind this root's future `ctx(temp)` commands to one copied executable.
///
/// This changes binary selection only. Ordinary hermetic environment,
/// analytics, local-usage, and daemon-autostart policy remain unchanged.
pub(crate) fn bind_test_ctx_binary(temp: &TempDir) -> PathBuf {
    let binary = copied_ctx_binary(temp);
    fs::write(
        temp.path().join(BOUND_CTX_BINARY_TEST_ROOT_MARKER),
        b"test-owned copied ctx binary\n",
    )
    .unwrap();
    binary
}

pub(crate) fn ctx(temp: &TempDir) -> Command {
    let copied = temp
        .path()
        .join(PERSISTENT_DAEMON_TEST_ROOT_MARKER)
        .is_file()
        || temp
            .path()
            .join(BOUND_CTX_BINARY_TEST_ROOT_MARKER)
            .is_file();
    let binary = if copied {
        copied_ctx_binary(temp)
    } else {
        ctx_binary(temp)
    };
    ctx_from_binary(temp, &binary)
}

pub(crate) fn data_root(temp: &TempDir) -> PathBuf {
    temp.path().join("ctx-data")
}

fn ctx_binary(_temp: &TempDir) -> PathBuf {
    #[cfg(not(ctx_cli_bazel_test))]
    if std::env::var_os("CARGO_BIN_EXE_ctx").is_none() {
        cleanup_tracked_tempdirs(Some(_temp.path()));
        eprintln!("skipping Bazel-owned CLI contract: CARGO_BIN_EXE_ctx is unset");
        std::process::exit(0);
    }
    let program = PathBuf::from(Command::cargo_bin("ctx").unwrap().get_program());
    std::env::current_dir().unwrap().join(program)
}

pub(crate) fn ctx_from_binary(temp: &TempDir, binary: &Path) -> Command {
    let mut command = Command::new(binary);
    apply_hermetic_env(&mut command, temp);
    command
}

pub(crate) fn ctx_with_enabled_daemon(temp: &TempDir) -> Command {
    let binary = copied_ctx_binary(temp);
    let mut command = ctx_from_binary(temp, &binary);
    command.env_remove("CTX_DAEMON_AUTOSTART_OFF");
    command
}

pub(crate) fn apply_hermetic_env(command: &mut Command, temp: &TempDir) {
    let persistent_daemon_test = temp
        .path()
        .join(PERSISTENT_DAEMON_TEST_ROOT_MARKER)
        .is_file();
    command.env("CTX_DATA_ROOT", data_root(temp));
    command.env("HOME", temp.path());
    // Human timestamp output must not inherit the developer or CI host zone.
    command.env("TZ", "UTC");
    command.env("CTX_ANALYTICS_ENABLED", "false");
    // Existing integration tests do not exercise local usage unless they opt in
    // explicitly. This keeps their temporary roots and output expectations stable.
    command.env("CTX_LOCAL_USAGE_ENABLED", "false");
    for name in [
        "CTX_ANALYTICS_OFF",
        "CTX_DISABLE_ANALYTICS",
        "CTX_INSTALL_DIAGNOSTICS_OFF",
        "CTX_DAEMON_OFF",
        "CTX_DISABLE_DAEMON",
        "CTX_UPGRADE_OFF",
        "CTX_DISABLE_AUTO_UPGRADE",
    ] {
        command.env_remove(name);
    }
    command.env_remove("CTX_DAEMON_ENABLED");
    if persistent_daemon_test {
        command.env_remove("CTX_DAEMON_AUTOSTART_OFF");
    } else {
        // Ordinary integration commands are process-local. Tests that permit
        // autostart must use an owned persistent-daemon root or retain an exact
        // foreground Child and terminate it explicitly.
        command.env("CTX_DAEMON_AUTOSTART_OFF", "1");
    }
    command.env_remove("CTX_QUIET");
    // Tests set CI explicitly when they need CI-only behavior.
    command.env_remove("CI");
    command.env_remove("GITHUB_ACTIONS");
    command.env_remove("BUILDKITE");
    command.env_remove("BUILDKITE_BUILD_ID");
    // Drop provider override variables inherited from the developer
    // machine so discovery never escapes the temp directory.
    command.env_remove("OPENCLAW_STATE_DIR");
    command.env_remove("HERMES_HOME");
    command.env_remove("ASTRBOT_ROOT");
    command.env_remove("SHELLEY_DB");
    command.env_remove("KILO_DB");
    command.env_remove("KIRO_HOME");
    command.env_remove("MIMOCODE_HOME");
    command.env_remove("MIMOCODE_CONFIG_DIR");
    command.env_remove("MIMOCODE_DB");
    command.env_remove("MIMOCODE_DISABLE_CHANNEL_DB");
    command.env_remove("FORGE_CONFIG");
    command.env_remove("VIBE_HOME");
    command.env_remove("CODEX_HOME");
    command.env_remove("CLAUDE_CONFIG_DIR");
    command.env_remove("COPILOT_HOME");
    if persistent_daemon_test {
        let xdg_config = temp.path().join(".config");
        let xdg_data = temp.path().join(".local/share");
        let xdg_state = temp.path().join(".local/state");
        let windows_local = temp.path().join("AppData/Local");
        let windows_roaming = temp.path().join("AppData/Roaming");
        let process_temp = temp.path().join("tmp");
        for path in [
            &xdg_config,
            &xdg_data,
            &xdg_state,
            &windows_local,
            &windows_roaming,
            &process_temp,
        ] {
            fs::create_dir_all(path).unwrap();
        }
        command.env("USERPROFILE", temp.path());
        command.env("XDG_CONFIG_HOME", &xdg_config);
        command.env("XDG_DATA_HOME", &xdg_data);
        command.env("XDG_STATE_HOME", &xdg_state);
        command.env("LOCALAPPDATA", &windows_local);
        command.env("APPDATA", &windows_roaming);
        command.env("TMPDIR", &process_temp);
        command.env("TEMP", &process_temp);
        command.env("TMP", &process_temp);
        for name in [
            "CLINE_DATA_DIR",
            "CLINE_DB_DATA_DIR",
            "CLINE_DIR",
            "CLINE_SANDBOX",
            "CLINE_SANDBOX_DATA_DIR",
            "CLINE_SESSION_DATA_DIR",
            "CODEBUDDY_CONFIG_DIR",
            "CONTINUE_GLOBAL_DIR",
            "CRUSH_GLOBAL_CONFIG",
            "CRUSH_GLOBAL_DATA",
            "CURSOR_DATA_DIR",
            "FILE_STORE",
            "FILE_STORE_PATH",
            "FLATPAK_XDG_DATA_HOME",
            "GEMINI_CLI_HOME",
            "GOOSE_PATH_ROOT",
            "JUNIE_HOME",
            "KIMI_CODE_HOME",
            "MUX_ROOT",
            "OH_PERSISTENCE_DIR",
            "OPENCLAW_HOME",
            "OPENHANDS_CONVERSATIONS_DIR",
            "OPENHANDS_PERSISTENCE_DIR",
            "OPENHANDS_USER_ID",
            "OPENCODE_DB",
            "PI_CODING_AGENT_DIR",
            "PI_CODING_AGENT_SESSION_DIR",
            "QODER_CONFIG_DIR",
            "QWEN_CODE_SYSTEM_DEFAULTS_PATH",
            "QWEN_CODE_SYSTEM_SETTINGS_PATH",
            "QWEN_CODE_TRUSTED_FOLDERS_PATH",
            "QWEN_HOME",
            "QWEN_RUNTIME_DIR",
            "SHARED_EVENT_STORAGE_PROVIDER",
            "VIBE_SESSION_LOGGING",
            "VIBE_SESSION_LOGGING__SAVE_DIR",
            "ZED_STATELESS",
            "CTX_HISTORY_PLUGIN_PATH",
            "CTX_PRO_HELPER",
            "CTX_RUNTIME_DIR",
            "CTX_SEARCH_SEMANTIC",
            "CTX_SEMANTIC_MODEL_ONNX",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            command.env_remove(name);
        }
    } else {
        command.env_remove("XDG_CONFIG_HOME");
        command.env_remove("XDG_DATA_HOME");
        command.env_remove("XDG_STATE_HOME");
        command.env_remove("LOCALAPPDATA");
        command.env_remove("APPDATA");
    }
}

pub(crate) fn copied_ctx_binary(temp: &TempDir) -> PathBuf {
    let target = test_binary_copy_path(temp);
    if !target.exists() {
        let source = ctx_binary(temp);
        copied_binary(temp, &source);
    }
    ensure_copied_ctx_binary_is_executable(temp, &target);
    target
}

fn ensure_copied_ctx_binary_is_executable(temp: &TempDir, target: &Path) {
    let ready = temp.path().join(READY_CTX_BINARY_TEST_ROOT_MARKER);
    if ready.is_file() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match std::process::Command::new(target).arg("--version").output() {
            Ok(output) if output.status.success() => {
                fs::write(&ready, b"test-owned copied ctx binary is executable\n").unwrap();
                return;
            }
            Ok(output) => {
                panic!(
                    "copied ctx binary {} failed its readiness probe: {}",
                    target.display(),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(error)
                if cfg!(unix) && error.raw_os_error() == Some(26) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                panic!(
                    "copied ctx binary {} failed its readiness probe: {error}",
                    target.display()
                );
            }
        }
    }
}

pub(super) fn test_binary_copy_path(temp: &TempDir) -> PathBuf {
    temp.path().join(if cfg!(windows) {
        "ctx-test-copy.exe"
    } else {
        "ctx-test-copy"
    })
}

pub(crate) fn copied_binary(temp: &TempDir, source: &Path) -> PathBuf {
    let target = test_binary_copy_path(temp);
    if target.exists() {
        return target;
    }
    // Publish the executable only after every write is complete. Multiple
    // commands in one test may race to request the copy; none may observe the
    // final path while a peer still has that inode open for writing.
    let stage_dir = Builder::new()
        .prefix(".ctx-test-copy-stage-")
        .tempdir_in(temp.path())
        .unwrap();
    let staged_path = stage_dir.path().join(if cfg!(windows) {
        "ctx-test-copy.exe"
    } else {
        "ctx-test-copy"
    });
    {
        let mut source_file = fs::File::open(source).unwrap();
        let mut staged_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)
            .unwrap();
        io::copy(&mut source_file, &mut staged_file).unwrap();
        staged_file.sync_all().unwrap();
        // Keep these handles lexically scoped: the inode is not renamed to its
        // executable path until every writer and source handle is closed.
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = fs::metadata(&staged_path).unwrap().permissions();
        permissions.set_mode(permissions.mode() | 0o700);
        fs::set_permissions(&staged_path, permissions).unwrap();
    }
    let staged = TempPath::try_from_path(staged_path).unwrap();
    match staged.persist_noclobber(&target) {
        Ok(()) => {}
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            drop(error.path);
        }
        Err(error) => {
            panic!(
                "publish copied test binary {}: {}",
                target.display(),
                error.error
            );
        }
    }
    target
}

pub(crate) fn terminate_and_reap_test_child(
    child: &mut Option<Child>,
    description: &str,
) -> Result<Option<u32>, String> {
    let Some(mut child) = child.take() else {
        return Ok(None);
    };
    let pid = child.id();
    if child
        .try_wait()
        .map_err(|error| format!("inspect {description} {pid}: {error}"))?
        .is_none()
    {
        if let Err(kill_error) = child.kill() {
            if child
                .try_wait()
                .map_err(|error| {
                    format!(
                        "inspect {description} {pid} after termination failed ({kill_error}): {error}"
                    )
                })?
                .is_none()
            {
                return Err(format!("terminate {description} {pid}: {kill_error}"));
            }
            return Ok(Some(pid));
        }
        child
            .wait()
            .map_err(|error| format!("reap {description} {pid}: {error}"))?;
    }
    Ok(Some(pid))
}

pub(crate) fn hosted_install_marker_path(binary: &Path) -> PathBuf {
    let mut marker = binary.as_os_str().to_owned();
    marker.push(".install.json");
    PathBuf::from(marker)
}

pub(crate) fn initialize_empty_store(temp: &TempDir) {
    fs::create_dir_all(temp.path().join(".codex").join("sessions")).unwrap();
    ctx_with_enabled_daemon(temp)
        .args(["setup", "--wait", "--progress", "none"])
        .assert()
        .success();
}

pub(crate) fn initialize_empty_store_with_env(
    temp: &TempDir,
    data_root: &Path,
    home: &Path,
    state: &Path,
) {
    fs::create_dir_all(home.join(".codex").join("sessions")).unwrap();
    ctx(temp)
        .args(["setup", "--progress", "none"])
        .env("CTX_DATA_ROOT", data_root)
        .env("HOME", home)
        .env("XDG_STATE_HOME", state)
        .env("LOCALAPPDATA", state)
        .assert()
        .success();
}

pub(crate) fn file_url(path: &Path) -> String {
    format!("file://{}", path.display())
}

pub(crate) fn json_output(command: &mut Command) -> Value {
    let output = command.assert().success().get_output().stdout.clone();
    serde_json::from_slice(&output).unwrap()
}

pub(crate) fn failure_json_output(command: &mut Command) -> Value {
    let output = command.assert().failure().get_output().stdout.clone();
    serde_json::from_slice(&output).unwrap()
}

pub(crate) fn success_stdout(command: &mut Command) -> String {
    let output = command.assert().success().get_output().stdout.clone();
    String::from_utf8(output).unwrap()
}

pub(crate) fn failure_stderr(command: &mut Command) -> String {
    let stderr = command.assert().failure().get_output().stderr.clone();
    String::from_utf8(stderr).unwrap()
}

#[cfg(all(test, not(ctx_cli_bazel_test)))]
#[test]
fn missing_ctx_binary_cleanup_removes_nested_tempdirs_including_readonly() {
    let dir = Builder::new()
        .prefix("ctx-cleanup-regression-")
        .tempdir()
        .unwrap()
        .keep();
    let nested = dir.join("readonly-bin");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("ctx"), b"stub").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
    }
    remove_tempdir_best_effort(&dir);
    assert!(
        !dir.exists(),
        "cleanup helper must remove scratch directory {}",
        dir.display()
    );
}

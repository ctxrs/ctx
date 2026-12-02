#[cfg(not(ctx_cli_bazel_test))]
use std::sync::Mutex;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::{Builder, TempDir};

#[cfg(not(ctx_cli_bazel_test))]
static TRACKED_TEMP_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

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
    track(temp.path());
    temp
}

#[cfg(not(ctx_cli_bazel_test))]
pub(crate) fn track(path: &Path) {
    let mut tracked = TRACKED_TEMP_DIRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tracked.retain(|entry| entry.exists());
    tracked.push(path.to_path_buf());
}

#[cfg(not(ctx_cli_bazel_test))]
pub(crate) fn cleanup(extra: Option<&Path>) {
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
        remove_best_effort(&path);
    }
}

#[cfg(not(ctx_cli_bazel_test))]
pub(crate) fn remove_best_effort(path: &Path) {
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

#[cfg(not(ctx_cli_bazel_test))]
pub(crate) fn skip_if_missing_ctx_binary(temp: &Path) {
    if std::env::var_os("CARGO_BIN_EXE_ctx").is_none() {
        cleanup(Some(temp));
        eprintln!("skipping Bazel-owned CLI contract: CARGO_BIN_EXE_ctx is unset");
        std::process::exit(0);
    }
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
    track(&dir);
    cleanup(None);
    assert!(
        !dir.exists(),
        "cleanup helper must remove scratch directory {}",
        dir.display()
    );
}

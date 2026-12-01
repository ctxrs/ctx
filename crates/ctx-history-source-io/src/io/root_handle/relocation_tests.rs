#[cfg(unix)]
use std::{
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use ctx_history_platform::platform_security::resolve_provider_source_path;

#[cfg(unix)]
use super::{
    platform,
    relocation::{open_relocated_named_source_with, ROUTE_CHANGED_DURING_OPEN_REASON},
    AuthorityOpenError, SYMLINK_PROVIDER_SOURCE_REASON,
};

#[cfg(unix)]
#[test]
fn relocated_open_maps_non_os_overlap_errors_to_rejected_instead_of_invalid_input() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let real = root.join("real");
    let link = root.join("link");
    fs::create_dir(&real).unwrap();
    symlink(&real, &link).unwrap();

    // Overlap error on initial resolution.
    let initial_error = open_relocated_named_source_with(
        &link,
        SYMLINK_PROVIDER_SOURCE_REASON,
        |_path| {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "synthetic overlap error",
            ))
        },
        |dir| platform::open_absolute(dir).map(|_| ()),
        platform::open_absolute,
    )
    .err()
    .expect("overlap error must fail");
    assert!(
        matches!(
            initial_error,
            AuthorityOpenError::Rejected(reason) if reason == SYMLINK_PROVIDER_SOURCE_REASON
        ),
        "expected Rejected, got {initial_error:?}"
    );

    // Overlap error on post-open recheck.
    let mut calls = 0usize;
    let recheck_error = open_relocated_named_source_with(
        &link,
        SYMLINK_PROVIDER_SOURCE_REASON,
        |path| {
            calls += 1;
            if calls == 1 {
                resolve_provider_source_path(path)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "synthetic post-open overlap race",
                ))
            }
        },
        |dir| platform::open_absolute(dir).map(|_| ()),
        platform::open_absolute,
    )
    .err()
    .expect("post-open overlap error must fail");
    assert!(
        matches!(
            recheck_error,
            AuthorityOpenError::Rejected(reason) if reason == ROUTE_CHANGED_DURING_OPEN_REASON
        ),
        "expected route-changed Rejected, got {recheck_error:?}"
    );
}

#[cfg(unix)]
#[test]
fn relocated_open_rechecks_object_stamp_even_when_resolved_pathname_is_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let target = root.join("target");
    let standby = root.join("standby");
    let link = root.join("link");
    fs::create_dir(&target).unwrap();
    fs::create_dir(&standby).unwrap();
    symlink(&target, &link).unwrap();

    let mut open_calls = 0usize;
    let error = open_relocated_named_source_with(
        &link,
        SYMLINK_PROVIDER_SOURCE_REASON,
        resolve_provider_source_path,
        |dir| platform::open_absolute(dir).map(|_| ()),
        |resolved| {
            open_calls += 1;
            let opened = platform::open_absolute(resolved)?;
            if open_calls == 1 {
                // Replace `target` in place with a different directory inode at
                // the exact same resolved pathname before the post-open check.
                let displaced = root.join("displaced");
                fs::rename(&target, &displaced).unwrap();
                fs::rename(&standby, &target).unwrap();
            }
            Ok(opened)
        },
    )
    .err()
    .expect("in-place replacement at the same pathname must be rejected");
    assert!(
        matches!(
            error,
            AuthorityOpenError::Rejected(reason) if reason == ROUTE_CHANGED_DURING_OPEN_REASON
        ),
        "expected route-changed Rejected, got {error:?}"
    );
}

#[cfg(unix)]
#[test]
fn relocated_open_validates_intermediate_chained_symlink_hop_mounts() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let local_a = root.join("local_a");
    let unqualified_mid = root.join("unqualified_mid");
    let local_target = root.join("local_target");
    fs::create_dir_all(&local_a).unwrap();
    fs::create_dir_all(&unqualified_mid).unwrap();
    fs::create_dir_all(&local_target).unwrap();

    let hop2 = unqualified_mid.join("hop2");
    symlink(&local_target, &hop2).unwrap();
    let hop1 = local_a.join("hop1");
    symlink(&hop2, &hop1).unwrap();

    let mut validated_dirs = Vec::<PathBuf>::new();
    let rejected = open_relocated_named_source_with(
        &hop1,
        SYMLINK_PROVIDER_SOURCE_REASON,
        resolve_provider_source_path,
        |dir: &Path| {
            validated_dirs.push(dir.to_path_buf());
            if dir == unqualified_mid {
                return Err(AuthorityOpenError::Rejected(
                    "unqualified intermediate mount",
                ));
            }
            platform::open_absolute(dir).map(|_| ())
        },
        platform::open_absolute,
    )
    .err()
    .expect("chained symlink hop through an unqualified mount must be rejected");
    assert!(
        matches!(
            rejected,
            AuthorityOpenError::Rejected("unqualified intermediate mount")
        ),
        "expected unqualified mount rejection, got {rejected:?}"
    );
    assert!(
        validated_dirs.contains(&unqualified_mid),
        "expected intermediate hop directory {} to be validated, saw {:?}",
        unqualified_mid.display(),
        validated_dirs
    );

    // When all hops are on qualified local mounts, the chained relocation opens.
    let opened = open_relocated_named_source_with(
        &hop1,
        SYMLINK_PROVIDER_SOURCE_REASON,
        resolve_provider_source_path,
        |dir| platform::open_absolute(dir).map(|_| ()),
        platform::open_absolute,
    )
    .expect("qualified chained directory symlink should open");
    assert!(matches!(opened, platform::OpenedPath::Directory { .. }));
}

#[cfg(unix)]
#[test]
fn relocated_open_rejects_file_symlinks_dangling_symlinks_and_loops() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();

    let file = root.join("file.jsonl");
    fs::write(&file, b"{}\n").unwrap();
    let file_link = root.join("file_link");
    symlink(&file, &file_link).unwrap();

    let dangling = root.join("dangling");
    symlink(root.join("missing"), &dangling).unwrap();

    let loop_a = root.join("loop_a");
    let loop_b = root.join("loop_b");
    symlink(&loop_b, &loop_a).unwrap();
    symlink(&loop_a, &loop_b).unwrap();

    for rejected_path in [&file_link, &dangling, &loop_a] {
        let error = open_relocated_named_source_with(
            rejected_path,
            SYMLINK_PROVIDER_SOURCE_REASON,
            resolve_provider_source_path,
            |dir| platform::open_absolute(dir).map(|_| ()),
            platform::open_absolute,
        )
        .err()
        .expect("unsafe symlink must be rejected");
        assert!(
            matches!(
                error,
                AuthorityOpenError::Rejected(reason) if reason == SYMLINK_PROVIDER_SOURCE_REASON
            ),
            "expected symlink rejection for {}, got {error:?}",
            rejected_path.display()
        );
    }
}

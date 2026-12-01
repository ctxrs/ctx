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
    diagnostics::map_changed_open_error,
    platform,
    relocation::{
        open_relocated_named_source_with, MAX_RELOCATION_SYMLINK_HOPS,
        ROUTE_CHANGED_DURING_OPEN_REASON,
    },
    AuthorityOpenError, SYMLINK_PROVIDER_SOURCE_REASON,
};
#[cfg(unix)]
use crate::SourceIoError;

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
fn relocated_open_accepts_case_folded_same_object_and_rejects_different_object() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let target = root.join("documents");
    let other = root.join("other");
    let link = root.join("link");
    fs::create_dir(&target).unwrap();
    fs::create_dir(&other).unwrap();
    symlink(&target, &link).unwrap();

    // Simulate case-insensitive APFS where canonicalize returns on-disk case
    // (`Documents`) while the hop walk retains literal spelling (`documents`),
    // and both spellings open the same underlying object.
    let canonical_case = root.join("Documents");
    let opened = open_relocated_named_source_with(
        &link,
        SYMLINK_PROVIDER_SOURCE_REASON,
        |_path| Ok(canonical_case.clone()),
        |dir| platform::open_absolute(dir).map(|_| ()),
        |candidate| {
            if candidate == canonical_case || candidate == target {
                platform::open_absolute(&target)
            } else {
                platform::open_absolute(candidate)
            }
        },
    )
    .expect("case-different pathname naming the same object must succeed");
    assert!(matches!(opened, platform::OpenedPath::Directory { .. }));

    // When `resolved != hop_resolved` names a different object, reject it.
    let mismatch = open_relocated_named_source_with(
        &link,
        SYMLINK_PROVIDER_SOURCE_REASON,
        |_path| Ok(other.clone()),
        |dir| platform::open_absolute(dir).map(|_| ()),
        platform::open_absolute,
    )
    .err()
    .expect("different object between hop walk and resolve_path must fail");
    assert!(
        matches!(
            mismatch,
            AuthorityOpenError::Rejected(reason) if reason == ROUTE_CHANGED_DURING_OPEN_REASON
        ),
        "expected route-changed Rejected, got {mismatch:?}"
    );
}

#[cfg(unix)]
#[test]
fn relocated_open_validates_intermediate_chained_symlink_hop_mounts_without_premature_traversal() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let local_a = root.join("local_a");
    let unqualified_mid = root.join("unqualified_mid");
    let local_target = root.join("local_target");
    fs::create_dir_all(&local_a).unwrap();
    fs::create_dir_all(&unqualified_mid).unwrap();
    fs::create_dir_all(&local_target).unwrap();

    // Point hop2 at a dangling target first to prove hop1 does NOT follow the
    // chain before validating `unqualified_mid`.
    let hop2 = unqualified_mid.join("hop2");
    symlink(root.join("nonexistent-downstream"), &hop2).unwrap();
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
        "expected unqualified mount rejection before downstream traversal, got {rejected:?}"
    );
    assert!(
        validated_dirs.contains(&unqualified_mid),
        "expected intermediate hop directory {} to be validated, saw {:?}",
        unqualified_mid.display(),
        validated_dirs
    );

    // Point hop2 to the qualified local target: the chained relocation opens.
    fs::remove_file(&hop2).unwrap();
    symlink(&local_target, &hop2).unwrap();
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
fn relocated_open_counts_symlink_hops_and_enforces_exact_hop_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let target = root.join("target");
    fs::create_dir(&target).unwrap();

    let mut prev = target;
    let mut links = Vec::new();
    for hop in 1..=(MAX_RELOCATION_SYMLINK_HOPS + 1) {
        let link = root.join(format!("hop_{hop}"));
        symlink(&prev, &link).unwrap();
        links.push(link.clone());
        prev = link;
    }

    // Exactly MAX_RELOCATION_SYMLINK_HOPS (32) hops succeeds.
    let mut validated_at_limit = 0usize;
    let at_limit = open_relocated_named_source_with(
        &links[MAX_RELOCATION_SYMLINK_HOPS - 1],
        SYMLINK_PROVIDER_SOURCE_REASON,
        resolve_provider_source_path,
        |dir| {
            validated_at_limit += 1;
            platform::open_absolute(dir).map(|_| ())
        },
        platform::open_absolute,
    )
    .expect("32-hop directory symlink chain must open");
    assert!(matches!(at_limit, platform::OpenedPath::Directory { .. }));
    // Each of the 32 hops validates its containing dir + its RequireDir target.
    assert_eq!(validated_at_limit, MAX_RELOCATION_SYMLINK_HOPS * 2);

    // MAX_RELOCATION_SYMLINK_HOPS + 1 (33) hops is rejected at hop 33.
    let mut validated_over_limit = 0usize;
    let over_limit = open_relocated_named_source_with(
        &links[MAX_RELOCATION_SYMLINK_HOPS],
        SYMLINK_PROVIDER_SOURCE_REASON,
        resolve_provider_source_path,
        |dir| {
            validated_over_limit += 1;
            platform::open_absolute(dir).map(|_| ())
        },
        platform::open_absolute,
    )
    .err()
    .expect("33-hop symlink chain must be rejected");
    assert!(matches!(
        over_limit,
        AuthorityOpenError::Rejected(reason) if reason == SYMLINK_PROVIDER_SOURCE_REASON
    ));
    assert_eq!(validated_over_limit, MAX_RELOCATION_SYMLINK_HOPS);
}

#[cfg(unix)]
#[test]
fn relocated_open_rejects_file_symlinks_dangling_symlinks_loops_and_allows_files_under_dir_links() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();

    let dir = root.join("real_dir");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("file.jsonl");
    fs::write(&file, b"{}\n").unwrap();
    let dir_link = root.join("dir_link");
    symlink(&dir, &dir_link).unwrap();

    // A regular file beneath a directory symlink opens as File.
    let opened_file = open_relocated_named_source_with(
        &dir_link.join("file.jsonl"),
        SYMLINK_PROVIDER_SOURCE_REASON,
        resolve_provider_source_path,
        |dir| platform::open_absolute(dir).map(|_| ()),
        platform::open_absolute,
    )
    .expect("regular file beneath directory symlink must open");
    assert!(matches!(opened_file, platform::OpenedPath::File { .. }));

    // A missing child beneath a valid directory symlink returns NotFound Io.
    let missing_child = open_relocated_named_source_with(
        &dir_link.join("missing.jsonl"),
        SYMLINK_PROVIDER_SOURCE_REASON,
        resolve_provider_source_path,
        |dir| platform::open_absolute(dir).map(|_| ()),
        platform::open_absolute,
    )
    .err()
    .expect("missing child must fail");
    assert!(
        matches!(
            missing_child,
            AuthorityOpenError::Io(ref error) if error.kind() == io::ErrorKind::NotFound
        ),
        "expected Io(NotFound), got {missing_child:?}"
    );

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

#[cfg(unix)]
#[test]
fn relocated_open_and_changed_diagnostics_map_eloop_and_enotdir_to_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let target = root.join("target");
    let link = root.join("link");
    fs::create_dir(&target).unwrap();
    symlink(&target, &link).unwrap();

    for errno in [libc::ELOOP, libc::ENOTDIR] {
        // Initial resolution ELOOP/ENOTDIR -> Rejected(rejected_reason).
        let initial = open_relocated_named_source_with(
            &link,
            SYMLINK_PROVIDER_SOURCE_REASON,
            |_path| Err(io::Error::from_raw_os_error(errno)),
            |dir| platform::open_absolute(dir).map(|_| ()),
            platform::open_absolute,
        )
        .err()
        .unwrap();
        assert!(
            matches!(
                initial,
                AuthorityOpenError::Rejected(reason) if reason == SYMLINK_PROVIDER_SOURCE_REASON
            ),
            "expected Rejected for initial errno {errno}, got {initial:?}"
        );

        // Post-open resolution ELOOP/ENOTDIR -> Rejected(ROUTE_CHANGED_DURING_OPEN_REASON).
        let mut resolve_calls = 0usize;
        let post_resolve = open_relocated_named_source_with(
            &link,
            SYMLINK_PROVIDER_SOURCE_REASON,
            |path| {
                resolve_calls += 1;
                if resolve_calls == 1 {
                    resolve_provider_source_path(path)
                } else {
                    Err(io::Error::from_raw_os_error(errno))
                }
            },
            |dir| platform::open_absolute(dir).map(|_| ()),
            platform::open_absolute,
        )
        .err()
        .unwrap();
        assert!(
            matches!(
                post_resolve,
                AuthorityOpenError::Rejected(reason) if reason == ROUTE_CHANGED_DURING_OPEN_REASON
            ),
            "expected route-changed Rejected for post-open resolve errno {errno}, got {post_resolve:?}"
        );

        // Post-open reopen ELOOP/ENOTDIR -> Rejected(ROUTE_CHANGED_DURING_OPEN_REASON).
        let mut open_calls = 0usize;
        let post_reopen = open_relocated_named_source_with(
            &link,
            SYMLINK_PROVIDER_SOURCE_REASON,
            resolve_provider_source_path,
            |dir| platform::open_absolute(dir).map(|_| ()),
            |resolved| {
                open_calls += 1;
                if open_calls == 1 {
                    platform::open_absolute(resolved)
                } else {
                    Err(AuthorityOpenError::Io(io::Error::from_raw_os_error(errno)))
                }
            },
        )
        .err()
        .unwrap();
        assert!(
            matches!(
                post_reopen,
                AuthorityOpenError::Rejected(reason) if reason == ROUTE_CHANGED_DURING_OPEN_REASON
            ),
            "expected route-changed Rejected for post-open reopen errno {errno}, got {post_reopen:?}"
        );

        // Diagnostics changed-open mapper maps ELOOP/ENOTDIR to InvalidProviderTranscriptPath.
        let mapped = map_changed_open_error(
            &link,
            AuthorityOpenError::Io(io::Error::from_raw_os_error(errno)),
        );
        assert!(
            matches!(mapped, SourceIoError::InvalidProviderTranscriptPath { .. }),
            "expected InvalidProviderTranscriptPath for errno {errno}, got {mapped:?}"
        );
    }
}

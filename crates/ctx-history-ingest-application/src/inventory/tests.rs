use super::*;

#[test]
fn file_accounting_does_not_contain_systemic_or_source_change_errors() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("session.jsonl");
    fs::write(&file, b"{}\n").unwrap();
    for error in [
        SourceIoError::SystemInvariant("test invariant"),
        SourceIoError::SourceChangedDuringCapture,
        SourceIoError::Io(std::io::ErrorKind::OutOfMemory.into()),
        SourceIoError::SystemIo {
            operation: "ctx-owned publication",
            source: std::io::ErrorKind::PermissionDenied.into(),
        },
    ] {
        let mut stats = SourceStats::default();
        assert!(account_unreadable_file(&mut stats, &file, error).is_err());
        assert_eq!(stats, SourceStats::default());
    }
}

#[test]
fn source_accounting_keeps_inventory_limits_fatal() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("session.jsonl"), b"{}\n").unwrap();
    let error = source_stats_with_inventory_limits(
        temp.path(),
        ProviderJsonlInventoryLimits {
            max_metadata_entries: 1,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<SourceIoError>(),
        Some(SourceIoError::ProviderJsonlInventoryLimitExceeded { .. })
    ));
}

#[cfg(unix)]
#[test]
fn unreadable_file_accounting_preserves_totals_without_a_partial_token() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("sidecar.jsonl");
    fs::write(&file, b"sidecar\n").unwrap();
    fs::write(temp.path().join("session.jsonl"), b"{}\n").unwrap();
    let before = source_stats(temp.path()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fs::File::open(&file);
    let result = source_stats(temp.path());
    let exact_file = source_stats(&file);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    if denied.is_ok() {
        return;
    }
    assert_eq!(
        denied.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let partial = result.unwrap();
    assert_eq!((partial.files, partial.bytes), (2, 11));
    assert_eq!((partial.files, partial.bytes), (before.files, before.bytes));
    assert!(partial.change_token.is_none());
    assert!(
        exact_file.is_err(),
        "an unreadable explicit root stays fatal"
    );
    assert!(source_stats(temp.path()).unwrap().change_token.is_some());
}

#[test]
fn source_stats_tolerates_live_appends_and_sibling_rename_churn() {
    use std::io::Write;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("proj-live");
    fs::create_dir_all(&project).unwrap();
    let live_file = project.join("active.jsonl");
    let peer_file = project.join("peer.jsonl");
    fs::write(&live_file, b"{\"type\":\"user\",\"text\":\"initial\"}\n").unwrap();
    fs::write(&peer_file, b"{\"type\":\"user\",\"text\":\"peer\"}\n").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);
    let live_writer = live_file.clone();
    let project_writer = project.clone();
    let writer = std::thread::spawn(move || {
        let mut seq = 0_u64;
        while !stop_writer.load(Ordering::Relaxed) {
            if let Ok(mut file) = fs::OpenOptions::new().append(true).open(&live_writer) {
                let _ = writeln!(file, "{{\"seq\":{seq}}}");
            }
            let tmp = project_writer.join(format!("sessions-index.json.tmp.{seq}"));
            let index = project_writer.join("sessions-index.json");
            if fs::write(&tmp, format!("{{\"version\":1,\"seq\":{seq}}}\n")).is_ok() {
                let _ = fs::rename(&tmp, &index);
            }
            let lock = project_writer.join(format!("transient-{seq}.lock"));
            if fs::write(&lock, b"1").is_ok() {
                let _ = fs::remove_file(&lock);
            }
            seq = seq.saturating_add(1);
        }
    });

    for _ in 0..25 {
        let dir_stats = source_stats(temp.path()).unwrap();
        assert!(dir_stats.files >= 2, "{dir_stats:?}");
        assert!(dir_stats.bytes > 0, "{dir_stats:?}");

        let file_stats = source_stats(&live_file).unwrap();
        assert_eq!(file_stats.files, 1);
        assert!(file_stats.bytes > 0);
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

use super::*;

fn republish(server: &HistoryServer, root: &Path, admin: &TokenFile, revisions: usize) {
    let token = &admin.credential.secret;
    let collection = &admin.collection;
    let mut previous = None;
    for revision in 0..revisions {
        let input = fixture(
            &root.join(format!("r{revision}")),
            "republished",
            &[&format!("revision {revision} pistachio")],
        );
        let request = stage(
            server,
            token,
            collection,
            &input,
            "pub",
            previous.clone(),
            &format!("k{revision}"),
        );
        server.publish(token, collection, request).unwrap();
        previous = Some(input.member.sha256.clone());
    }
}

#[test]
fn sweep_halves_a_batch_rejected_for_deletion_density() {
    let root = tempfile::tempdir().unwrap();
    let (server, admin) = bootstrap(root.path());
    republish(&server, root.path(), &admin, 11);
    server.hooks.set_density_limit(Some(3));
    // The unbounded batch is rejected every time; retrying it cannot progress.
    for _ in 0..2 {
        assert!(matches!(
            server.index_pending(&admin.collection, 16),
            Err(Error::Index(
                ctx_history_index::IndexError::CandidateDeletionDensityExceeded { .. }
            ))
        ));
    }
    let mut cursor = String::new();
    server.index_sweep(&mut cursor).unwrap();
    let status = server
        .status(&admin.credential.secret, &admin.collection)
        .unwrap();
    // 16 -> 8 -> 4 are rejected; the first accepted halving is 2.
    assert_eq!(status.searchable_sequence, 2);
    while server
        .status(&admin.credential.secret, &admin.collection)
        .unwrap()
        .searchable_sequence
        < 11
    {
        server.index_sweep(&mut cursor).unwrap();
    }
    server.hooks.set_density_limit(None);
    let hits = find(
        &server,
        &admin.credential.secret,
        &admin.collection,
        "pistachio",
    );
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("revision 10"));
}

#[test]
fn sweep_reports_a_single_operation_still_rejected() {
    let root = tempfile::tempdir().unwrap();
    let (server, admin) = bootstrap(root.path());
    republish(&server, root.path(), &admin, 4);
    server.hooks.set_density_limit(Some(0));
    let mut cursor = String::new();
    assert!(server.index_sweep(&mut cursor).is_err());
    assert_eq!(
        server
            .status(&admin.credential.secret, &admin.collection)
            .unwrap()
            .searchable_sequence,
        0
    );
}

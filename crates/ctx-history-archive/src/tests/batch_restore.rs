use super::*;

fn fixture_archive(
    root: &Path,
    name: &str,
    view: &str,
    events: &[CoreRecord],
) -> std::path::PathBuf {
    let index = root.join(format!("{name}-index"));
    publish(&index, events, 1);
    let archive = root.join(name);
    let mut identity = identity();
    identity.view = view.to_owned();
    export(
        &VerifiedIndex::open_pinned(&index).unwrap(),
        &archive,
        identity,
        &Selection::default(),
    )
    .unwrap();
    archive
}

fn view_options(view: &str) -> RestoreOptions {
    let mut options = options();
    options.binding.identity.view = view.to_owned();
    options
}

fn input<'a>(archive: &'a Path, options: &'a RestoreOptions) -> RestoreInput<'a> {
    RestoreInput { archive, options }
}

fn pin(root: &Path) -> VerifiedIndex {
    VerifiedIndex::open_pinned(root.join("search/lexical")).unwrap()
}

#[test]
fn batch_matches_serial_restore_and_keeps_views_distinct() {
    let temp = tempdir().unwrap();
    let event = record(&source(), "same-session", 1, "view evidence");
    let views = ["first-view", "second-view"];
    let archives = [
        fixture_archive(temp.path(), "first", views[0], std::slice::from_ref(&event)),
        fixture_archive(
            temp.path(),
            "second",
            views[1],
            std::slice::from_ref(&event),
        ),
    ];
    let options = views.map(view_options);
    let serial = temp.path().join("serial");
    for (archive, options) in archives.iter().zip(&options) {
        restore(archive, &serial, options).unwrap();
    }
    let inputs = [
        input(&archives[0], &options[0]),
        input(&archives[1], &options[1]),
    ];
    let batch = temp.path().join("batch");
    let receipt = restore_batch(&inputs, &batch, writer_options()).unwrap();
    assert_eq!(receipt.receipts.len(), 2);
    let pointer: serde_json::Value = serde_json::from_reader(
        fs::File::open(batch.join("search/lexical/active-generation.json")).unwrap(),
    )
    .unwrap();
    assert!(pointer["previous"].is_null(), "{pointer}");
    assert!(receipt
        .receipts
        .iter()
        .all(|entry| entry.generation_id == receipt.generation_id && entry.imported_members == 1));

    let serial_index = pin(&serial);
    let batch_index = pin(&batch);
    assert_eq!(batch_index.generation_id(), receipt.generation_id);
    assert_eq!(batch_index.document_count(), 2);
    assert_eq!(
        source_identities(&batch_index).unwrap(),
        source_identities(&serial_index).unwrap()
    );
    let event_ids = options
        .each_ref()
        .map(|options| mapped_event(&options.binding, event.session_id, event.event_id).unwrap());
    assert_ne!(event_ids[0], event_ids[1]);
    for (i, id) in event_ids.into_iter().enumerate() {
        let expected = serial_index
            .core_record_by_id(id.as_uuid())
            .unwrap()
            .unwrap();
        assert_eq!(
            batch_index.core_record_by_id(id.as_uuid()).unwrap(),
            Some(expected)
        );
        let reexport = export_data_root(
            &batch,
            &temp.path().join(format!("reexport-{i}")),
            options[i].binding.identity.clone(),
            &Selection::default(),
        )
        .unwrap();
        assert_eq!(
            reexport.manifest.inventory_sha256,
            verify(&archives[i]).unwrap().inventory_sha256
        );
    }
    let replay = restore_batch(&inputs, &batch, writer_options()).unwrap();
    assert_eq!(replay.generation_id, receipt.generation_id);
    assert!(replay
        .receipts
        .iter()
        .all(|entry| entry.imported_members == 0 && entry.unchanged_members == 1));
}

#[test]
fn late_conflicts_and_duplicate_sources_leave_the_base_active() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("archive-root");
    let first = record(&source(), "same-session", 1, "first event");
    let newer = record(&source(), "same-session", 2, "newer event");
    let prior = fixture_archive(temp.path(), "prior", "work", std::slice::from_ref(&first));
    let next = fixture_archive(temp.path(), "next", "work", &[first.clone(), newer]);
    let extra = fixture_archive(temp.path(), "extra", "other", &[first]);
    let work = view_options("work");
    let other = view_options("other");
    let before = restore(&prior, &root, &work).unwrap();
    let conflict = [input(&extra, &other), input(&next, &work)];
    assert!(matches!(
        restore_batch(&conflict, &root, writer_options()),
        Err(ArchiveError::Conflict { .. })
    ));
    let duplicates = [input(&extra, &other), input(&extra, &other)];
    let error = restore_batch(&duplicates, &root, writer_options()).unwrap_err();
    assert!(error.to_string().contains("same restore source"), "{error}");
    let index = pin(&root);
    assert_eq!(index.generation_id(), before.generation_id);
    assert_eq!(index.document_count(), 1);

    let old_member = members(&prior).remove(0);
    let mut correct = work;
    correct
        .expected_predecessors
        .insert(old_member.path, old_member.sha256);
    let batch = [input(&extra, &other), input(&next, &correct)];
    let after = restore_batch(&batch, &root, writer_options()).unwrap();
    assert_ne!(after.generation_id, before.generation_id);
    assert_eq!(pin(&root).document_count(), 3);
    assert_eq!(index.document_count(), 1);
    assert_eq!(
        restore_batch(&batch, &root, writer_options())
            .unwrap()
            .generation_id,
        after.generation_id
    );
}

#[test]
fn batch_publication_keeps_archive_payloads_held_by_an_older_reader() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("archive-root");
    let mut events = vec![record(&source(), "growing", 1, "old reader event")];
    let archive = fixture_archive(temp.path(), "initial", "work", &events);
    let initial = restore(&archive, &root, &view_options("work")).unwrap();
    let reader = pin(&root);
    let mut previous = members(&archive).remove(0);

    for (revision, side_view) in [(2, "second-view"), (3, "third-view")] {
        events.push(record(&source(), "growing", revision, "later event"));
        let current = fixture_archive(
            temp.path(),
            &format!("revision-{revision}"),
            "work",
            &events,
        );
        let side = fixture_archive(temp.path(), side_view, side_view, &events[..1]);
        let other = view_options(side_view);
        let mut options = view_options("work");
        options
            .expected_predecessors
            .insert(previous.path, previous.sha256);
        restore_batch(
            &[input(&current, &options), input(&side, &other)],
            &root,
            writer_options(),
        )
        .unwrap();
        previous = members(&current).remove(0);
    }

    let old_payload = root.join("archives").join(&initial.snapshot_id);
    assert!(prune(&root, true).unwrap().deferred_generations);
    assert!(old_payload.is_dir());
    let copied = temp.path().join("pinned");
    crate::retained::export_pinned(
        &root,
        &reader,
        &copied,
        view_options("work").binding.identity,
        &crate::selection::SessionSelection::explicit(&Selection::default()),
    )
    .unwrap();
    assert_eq!(archive_records(&copied), events[..1]);

    drop(reader);
    assert_eq!(
        prune(&root, true).unwrap().reclaimed_snapshot_ids,
        vec![initial.snapshot_id]
    );
    assert!(!old_payload.exists());
}

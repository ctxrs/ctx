use super::*;

#[test]
fn pin_generation_reuses_process_cache_and_invalidates_on_publish_and_rollback() -> FlatResult<()> {
    let temporary = tempfile::tempdir()
        .map_err(|source| io_error("create test directory", Path::new("."), source))?;
    let root = temporary.path();
    let writer = FlatSegmentStore::open(root, contract())?;
    let first = Uuid::from_u128(101);
    let second = Uuid::from_u128(102);

    writer.publish_replacement_event_chunks(
        &[replacement(
            first,
            10,
            1,
            vec![chunk(0, [1.0, 0.0, 0.0, 0.0])],
        )],
        &[],
    )?;

    // First read-only open loads generation 1 from disk.
    let reader_a = FlatSegmentStore::open_read_only(root, contract())?;
    let pin_a = reader_a
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected gen 1".to_owned()))?;
    assert_eq!(pin_a.generation(), 1);
    assert_eq!(reader_a.active_generation_load_count(), 1);

    // Second independent read-only open hits the process cache with 0 reloads.
    let reader_b = FlatSegmentStore::open_read_only(root, contract())?;
    let pin_b = reader_b
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected cached gen 1".to_owned()))?;
    assert_eq!(pin_b.generation(), 1);
    assert_eq!(pin_b.generation_hash(), pin_a.generation_hash());
    assert_eq!(reader_b.active_generation_load_count(), 0);
    assert_eq!(visible_chunks(&pin_b), visible_chunks(&pin_a));

    // Publishing generation 2 invalidates the cached pin while keeping gen 1 visible.
    writer.publish_replacement_event_chunks(
        &[replacement(
            second,
            20,
            2,
            vec![chunk(0, [0.0, 1.0, 0.0, 0.0])],
        )],
        &[],
    )?;

    let reader_c = FlatSegmentStore::open_read_only(root, contract())?;
    let pin_c = reader_c
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected gen 2".to_owned()))?;
    assert_eq!(pin_c.generation(), 2);
    assert_eq!(reader_c.active_generation_load_count(), 1);
    assert_eq!(
        visible_chunks(&pin_c),
        vec![
            (first, 10, 0, vec![1.0, 0.0, 0.0, 0.0]),
            (second, 20, 0, vec![0.0, 1.0, 0.0, 0.0]),
        ]
    );

    // Another open at gen 2 hits cache again.
    let reader_d = FlatSegmentStore::open_read_only(root, contract())?;
    let pin_d = reader_d
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected cached gen 2".to_owned()))?;
    assert_eq!(pin_d.generation(), 2);
    assert_eq!(reader_d.active_generation_load_count(), 0);

    // Rolling back gen 2 invalidates the cache and returns to gen 1.
    writer.rollback_active_manifest()?;
    let reader_e = FlatSegmentStore::open_read_only(root, contract())?;
    let pin_e = reader_e
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected rolled-back gen 1".to_owned()))?;
    assert_eq!(pin_e.generation(), 1);
    assert_eq!(reader_e.active_generation_load_count(), 1);
    assert_eq!(
        visible_chunks(&pin_e),
        vec![(first, 10, 0, vec![1.0, 0.0, 0.0, 0.0])]
    );
    Ok(())
}

#[test]
fn superseded_segments_are_not_mapped_while_active_segments_remain_verified() -> FlatResult<()> {
    let temporary = tempfile::tempdir()
        .map_err(|source| io_error("create test directory", Path::new("."), source))?;
    let root = temporary.path();
    let writer = FlatSegmentStore::open(root, contract())?;
    let event = Uuid::from_u128(201);

    writer.publish_replacement_event_chunks(
        &[replacement(
            event,
            10,
            1,
            vec![chunk(0, [1.0, 0.0, 0.0, 0.0])],
        )],
        &[],
    )?;
    writer.publish_replacement_event_chunks(
        &[replacement(
            event,
            20,
            2,
            vec![chunk(0, [0.0, 1.0, 0.0, 0.0])],
        )],
        &[],
    )?;

    let reader = FlatSegmentStore::open_read_only(root, contract())?;
    let pinned = reader
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected gen 2".to_owned()))?;
    assert_eq!(pinned.scan_segments().len(), 2);
    assert_eq!(pinned.scan_segments()[0].active_chunk_count(), 0);
    assert_eq!(pinned.scan_segments()[1].active_chunk_count(), 1);
    assert_eq!(
        pinned
            .non_empty_scan_segments()
            .map(|(index, _)| index)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert!(pinned.event_chunk_range(event).is_some());
    Ok(())
}

#[test]
fn compaction_recovery_and_ready_empty_drop_unreferenced_segments_from_cache() -> FlatResult<()> {
    let temporary = tempfile::tempdir()
        .map_err(|source| io_error("create test directory", Path::new("."), source))?;
    let root = temporary.path();
    let writer = FlatSegmentStore::open(root, contract())?;
    let first = Uuid::from_u128(301);
    let second = Uuid::from_u128(302);

    writer.publish_replacement_event_chunks(
        &[replacement(
            first,
            10,
            1,
            vec![chunk(0, [1.0, 0.0, 0.0, 0.0])],
        )],
        &[],
    )?;
    writer.publish_replacement_event_chunks(
        &[replacement(
            second,
            20,
            2,
            vec![chunk(0, [0.0, 1.0, 0.0, 0.0])],
        )],
        &[],
    )?;

    let reader = FlatSegmentStore::open_read_only(root, contract())?;
    let pinned = reader
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected gen 2".to_owned()))?;
    assert_eq!(pinned.generation(), 2);
    assert_eq!(cached_active_segment_count(root), 2);
    drop(pinned);

    // Full compaction replaces gen 1 & gen 2 with gen 3 and must immediately drop old mmaps.
    let compacted = writer.compact_coordinated()?;
    assert!(compacted.published);
    assert_eq!(cached_active_segment_count(root), 0);

    // Pinning the compacted generation caches only the single compacted segment.
    let reader_compacted = FlatSegmentStore::open_read_only(root, contract())?;
    let pinned_compacted = reader_compacted
        .pin_generation()?
        .ok_or_else(|| FlatStoreError::Corrupt("expected compacted gen".to_owned()))?;
    assert_eq!(pinned_compacted.active_event_count(), 2);
    assert_eq!(cached_active_segment_count(root), 1);
    drop(pinned_compacted);

    // Tombstoning all active events (ReadyEmpty transition) drops all cached segment mmaps.
    writer.publish_replacement_event_chunks(&[], &[first, second])?;
    assert_eq!(cached_active_segment_count(root), 0);

    // Simulate a reader cache that had active segments cached when another process emptied the store.
    writer.publish_replacement_event_chunks(
        &[replacement(
            first,
            30,
            3,
            vec![chunk(0, [0.0, 0.0, 1.0, 0.0])],
        )],
        &[],
    )?;
    let _ = reader_compacted.pin_generation()?;
    assert_eq!(cached_active_segment_count(root), 1);

    // Re-opening writable runs recover_internal_coordinated on the matching-contract branch.
    let _reopened_writer = FlatSegmentStore::open(root, contract())?;
    // Calling select_manifest_cached after emptying (without pinning) must also drop cached segments.
    writer.publish_replacement_event_chunks(&[], &[first])?;
    let selected = select_manifest_cached(root, &contract())?
        .ok_or_else(|| FlatStoreError::Corrupt("expected empty manifest".to_owned()))?;
    assert_eq!(selected.envelope.manifest.active_events, 0);
    assert_eq!(cached_active_segment_count(root), 0);
    Ok(())
}

#[test]
fn remove_recoverable_file_treats_windows_sharing_violation_as_busy() {
    let sharing = std::io::Error::from_raw_os_error(32);
    assert!(is_busy_remove_error_for_platform(&sharing, true));
    assert!(!is_busy_remove_error_for_platform(&sharing, false));

    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert!(is_busy_remove_error_for_platform(&denied, true));
    assert!(is_busy_remove_error_for_platform(&denied, false));

    let would_block = std::io::Error::from(std::io::ErrorKind::WouldBlock);
    assert!(is_busy_remove_error_for_platform(&would_block, true));
    assert!(is_busy_remove_error_for_platform(&would_block, false));
}

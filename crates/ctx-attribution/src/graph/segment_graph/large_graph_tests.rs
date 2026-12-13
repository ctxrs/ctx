use std::collections::BTreeMap;
use std::path::Path;

use super::*;
use crate::graph::git::CertifiedLiveRoot;
use crate::graph::segment::EventTombstone;
use crate::protocol::ResourceKind;

#[test]
fn repeated_live_root_observations_are_folded_before_query_bounds() {
    let records = records(1);
    let projection = batch(
        &records,
        vec![vec![live_root_fact(&records[0], "/tmp/repeated", '1', 10)]],
    );
    let projected = project_core_batch(&projection).expect("live root projection");
    let template = projected
        .records
        .iter()
        .find(|record| record.fact_family.as_str() == REPOSITORY_LIVE_ACCESS)
        .cloned()
        .expect("live root record");
    let mut template = template;
    template.scope = None;
    template.direct_actor = None;
    template.index_terms = vec![REPOSITORY.to_owned()];
    let repeated = (0..70_000).map(|_| template.clone()).collect::<Vec<_>>();
    let directory = tempfile::tempdir().expect("segment directory");
    let graph = open_graph(directory.path(), synthetic_receipt(), repeated);
    let identity = RepositoryWorktreeIdentity {
        repository_id: REPOSITORY.to_owned(),
        worktree_id: Some(WORKTREE.to_owned()),
    };
    let roots = GitBlameAuthority::certified_live_root_candidates(&graph, &identity)
        .expect("repeated live roots");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].path, Path::new("/tmp/repeated"));
}

#[test]
fn ascending_live_root_observations_scan_newest_first_for_candidates_and_revalidation() {
    let records = records(1);
    let projection = batch(
        &records,
        vec![vec![live_root_fact(&records[0], "/tmp/ascending", '1', 1)]],
    );
    let projected = project_core_batch(&projection).expect("live root projection");
    let template = projected
        .records
        .iter()
        .find(|record| record.fact_family.as_str() == REPOSITORY_LIVE_ACCESS)
        .cloned()
        .expect("live root record");
    let mut template = template;
    template.scope = None;
    template.direct_actor = None;
    template.index_terms = vec![
        REPOSITORY.to_owned(),
        template.subject.graph_id().expect("worktree graph id"),
    ];
    template.index_terms.sort();
    template.index_terms.dedup();
    let repeated = (1..=270_000_i64)
        .map(|observed_at| {
            let mut record = template.clone();
            record.record_id = format!("ascending-{observed_at}");
            record.event_owner.event_id = format!("ascending-event-{observed_at}");
            record.event_owner.event_sequence = u64::try_from(observed_at).expect("sequence");
            record.occurred_at_unix_ms = Some(observed_at);
            record.attributes.insert(
                "observed_at_unix_ms".to_owned(),
                crate::graph::segment::AttributeValue::Integer(observed_at),
            );
            record
        })
        .collect::<Vec<_>>();
    let directory = tempfile::tempdir().expect("segment directory");
    let split = 135_000;
    let older = write_segment(
        directory.path(),
        0x61,
        repeated[..split].to_vec(),
        Vec::new(),
    );
    let newer = write_segment(
        directory.path(),
        0x62,
        repeated[split..].to_vec(),
        Vec::new(),
    );
    let mut older = older;
    let mut newer = newer;
    older.publication_generation = 1;
    newer.publication_generation = 1;
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![older, newer],
        None,
    );
    let graph = pin_graph(directory.path());
    let identity = RepositoryWorktreeIdentity {
        repository_id: REPOSITORY.to_owned(),
        worktree_id: Some(WORKTREE.to_owned()),
    };
    let roots = GitBlameAuthority::certified_live_root_candidates(&graph, &identity)
        .expect("ascending live roots");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].observed_at_unix_ms, 270_000);
    GitBlameAuthority::revalidate_certified_live_root(&graph, &roots[0])
        .expect("ascending root revalidation");
}

#[test]
fn tombstoned_latest_live_root_falls_back_to_an_older_authorized_root() {
    let records = records(2);
    let projection = batch(
        &records,
        vec![
            vec![live_root_fact(&records[0], "/tmp/old-root", '1', 10)],
            vec![live_root_fact(&records[1], "/tmp/new-root", '2', 20)],
        ],
    );
    let projected = project_core_batch(&projection).expect("live root projection");
    let old = projected
        .records
        .iter()
        .find(|record| {
            record.attributes.get("observed_at_unix_ms")
                == Some(&crate::graph::segment::AttributeValue::Integer(10))
        })
        .cloned()
        .expect("old root record");
    let new = projected
        .records
        .iter()
        .find(|record| {
            record.attributes.get("observed_at_unix_ms")
                == Some(&crate::graph::segment::AttributeValue::Integer(20))
        })
        .cloned()
        .expect("new root record");
    let new_owner = projected
        .owners
        .iter()
        .find(|owner| owner.event_id == new.event_owner.event_id)
        .expect("new root owner")
        .tombstone();
    let directory = tempfile::tempdir().expect("segment directory");
    let mut tombstone = write_segment(directory.path(), 0x81, Vec::new(), vec![new_owner]);
    tombstone.publication_generation = 4;
    let mut new_segment = write_segment(directory.path(), 0x82, vec![new], Vec::new());
    new_segment.publication_generation = 3;
    let mut old_segment = write_segment(directory.path(), 0x83, vec![old], Vec::new());
    old_segment.publication_generation = 2;
    publish(directory.path(), synthetic_receipt(), Vec::new(), None);
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![old_segment.clone()],
        None,
    );
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![new_segment.clone(), old_segment.clone()],
        None,
    );
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![tombstone, new_segment.clone(), old_segment.clone()],
        None,
    );
    let graph = SegmentGraph::open(directory.path(), None).expect("layered live root graph");
    let identity = RepositoryWorktreeIdentity {
        repository_id: REPOSITORY.to_owned(),
        worktree_id: Some(WORKTREE.to_owned()),
    };
    let roots = GitBlameAuthority::certified_live_root_candidates(&graph, &identity)
        .expect("fallback live root");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].path, Path::new("/tmp/old-root"));
}

#[test]
fn repeated_newer_tombstone_pages_are_cached_across_older_pages() {
    let directory = tempfile::tempdir().expect("segment directory");
    let core_records = records(32);
    let facts = core_records
        .iter()
        .map(|record| {
            vec![fact(
                record,
                FILE_TOUCHED,
                ResourceRef::in_repository(ResourceKind::File, "needle", REPOSITORY),
                "touched_by",
                None,
                Some(1_700_000_000_100),
                EnvelopeConfidence::Verified,
                EnvelopeFactState::Asserted,
                BTreeMap::new(),
            )]
        })
        .collect::<Vec<_>>();
    let older_records = project_core_batch(&batch(&core_records, facts))
        .expect("older record projection")
        .records;
    let older_records = (0..(16 * 256))
        .map(|index| {
            let mut record = older_records[index % older_records.len()].clone();
            record.record_id = format!("older-{index}");
            record
        })
        .collect::<Vec<_>>();
    let real_tombstones = older_records[..32]
        .iter()
        .map(|record| record.event_owner.tombstone())
        .collect::<Vec<_>>();
    let source_id = real_tombstones[0].source_id.clone();
    let fence_tombstones = vec![
        EventTombstone {
            source_id: source_id.clone(),
            event_id: "!".to_owned(),
            event_sequence: 0,
        },
        EventTombstone {
            source_id,
            event_id: "~".to_owned(),
            event_sequence: 0,
        },
    ];
    let mut segments = (0..20)
        .map(|index| {
            let mut tombstones = fence_tombstones.clone();
            if index == 19 {
                tombstones.extend(real_tombstones.clone());
            }
            let mut segment = write_segment(
                directory.path(),
                0xa0 + u8::try_from(index).expect("newer segment byte"),
                Vec::new(),
                tombstones,
            );
            segment.publication_generation = 2;
            segment
        })
        .collect::<Vec<_>>();
    let mut older_segment = write_segment(directory.path(), 0xc0, older_records, Vec::new());
    older_segment.publication_generation = 1;
    segments.push(older_segment);
    publish(directory.path(), synthetic_receipt(), Vec::new(), None);
    publish(directory.path(), synthetic_receipt(), segments, None);
    let graph = pin_graph(directory.path());
    let records = graph
        .serving_records_for_test(FILE_TOUCHED, Some(REPOSITORY), "needle")
        .expect("cached tombstone pages");
    assert!(records.is_empty());
}

#[test]
fn equal_timestamp_live_roots_keep_distinct_root_keys() {
    let records = records(2);
    let projection = batch(
        &records,
        vec![
            vec![live_root_fact(&records[0], "/tmp/new-a", '2', 20)],
            vec![live_root_fact(&records[1], "/tmp/new-b", '3', 20)],
        ],
    );
    let projected = project_core_batch(&projection).expect("live root projection");
    let directory = tempfile::tempdir().expect("segment directory");
    // The records are split across readers so the first equal-timestamp root
    // has already established latest_observed before the second is evaluated.
    let roots = projected
        .records
        .iter()
        .filter(|record| record.fact_family.as_str() == REPOSITORY_LIVE_ACCESS)
        .cloned()
        .collect::<Vec<_>>();
    let segments = roots
        .into_iter()
        .enumerate()
        .map(|(index, record)| {
            let mut segment = write_segment(
                directory.path(),
                0xd0 + u8::try_from(index).expect("root segment byte"),
                vec![record],
                Vec::new(),
            );
            segment.publication_generation = 1;
            segment
        })
        .collect::<Vec<_>>();
    publish(directory.path(), synthetic_receipt(), segments, None);
    let graph = pin_graph(directory.path());
    let identity = RepositoryWorktreeIdentity {
        repository_id: REPOSITORY.to_owned(),
        worktree_id: Some(WORKTREE.to_owned()),
    };
    let roots = GitBlameAuthority::certified_live_root_candidates(&graph, &identity)
        .expect("equal timestamp roots");
    assert_eq!(roots.len(), 2);
    assert_eq!(
        GitBlameAuthority::revalidate_certified_live_root(&graph, &roots[0]),
        Err(QueryError::RepositoryUnavailable)
    );
}

#[test]
fn multi_page_live_root_tombstones_fall_back_across_pages() {
    let records = records(260);
    let projection = batch(
        &records,
        records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                vec![live_root_fact(
                    record,
                    &format!("/tmp/root-{index}"),
                    char::from(b'a' + u8::try_from(index % 26).expect("fingerprint byte")),
                    i64::try_from(index + 1).expect("observation"),
                )]
            })
            .collect(),
    );
    let projected = project_core_batch(&projection).expect("live root projection");
    let live_records = projected
        .records
        .iter()
        .filter(|record| record.fact_family.as_str() == REPOSITORY_LIVE_ACCESS)
        .cloned()
        .collect::<Vec<_>>();
    let old = live_records[0].clone();
    let new = live_records[1..].to_vec();
    let newest_258 = new[1..]
        .iter()
        .map(|record| record.event_owner.tombstone())
        .collect::<Vec<_>>();
    let directory = tempfile::tempdir().expect("segment directory");
    let mut tombstone = write_segment(directory.path(), 0xe1, Vec::new(), newest_258);
    tombstone.publication_generation = 4;
    let mut new_segment = write_segment(directory.path(), 0xe2, new.clone(), Vec::new());
    new_segment.publication_generation = 3;
    let mut old_segment = write_segment(directory.path(), 0xe3, vec![old], Vec::new());
    old_segment.publication_generation = 2;
    publish(directory.path(), synthetic_receipt(), Vec::new(), None);
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![old_segment.clone()],
        None,
    );
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![new_segment.clone(), old_segment.clone()],
        None,
    );
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![tombstone, new_segment.clone(), old_segment.clone()],
        None,
    );
    let graph = pin_graph(directory.path());
    let identity = RepositoryWorktreeIdentity {
        repository_id: REPOSITORY.to_owned(),
        worktree_id: Some(WORKTREE.to_owned()),
    };
    let roots = GitBlameAuthority::certified_live_root_candidates(&graph, &identity)
        .expect("multi-page fallback");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].path, Path::new("/tmp/root-1"));

    let mut all_tombstone = write_segment(
        directory.path(),
        0xe4,
        Vec::new(),
        new.iter()
            .map(|record| record.event_owner.tombstone())
            .collect(),
    );
    all_tombstone.publication_generation = 5;
    publish(
        directory.path(),
        synthetic_receipt(),
        vec![all_tombstone, new_segment, old_segment],
        None,
    );
    let graph = pin_graph(directory.path());
    let roots = GitBlameAuthority::certified_live_root_candidates(&graph, &identity)
        .expect("old-root fallback");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].path, Path::new("/tmp/root-0"));
}

#[test]
fn live_root_authority_rejects_stale_and_ambiguous_latest_roots() {
    let records = records(3);
    let projection = batch(
        &records,
        vec![
            vec![live_root_fact(&records[0], "/tmp/old", '1', 10)],
            vec![live_root_fact(&records[1], "/tmp/new-a", '2', 20)],
            vec![live_root_fact(&records[2], "/tmp/new-b", '3', 20)],
        ],
    );
    let projected = project_core_batch(&projection).expect("live root projection");
    let old = projected
        .records
        .iter()
        .find(|record| {
            record.attributes.get("local_root")
                == Some(&crate::graph::segment::AttributeValue::String(
                    "/tmp/old".to_owned(),
                ))
        })
        .expect("old root");
    let stale = CertifiedLiveRoot {
        worktree_resource_id: old.subject.graph_id().expect("worktree id"),
        repository_resource_id: old
            .object
            .as_ref()
            .expect("repository")
            .graph_id()
            .expect("repository id"),
        path: "/tmp/old".into(),
        security_geometry_fingerprint: "1".repeat(64),
        observed_at_unix_ms: 10,
    };
    let directory = tempfile::tempdir().expect("segment directory");

    let graph = open_graph(directory.path(), synthetic_receipt(), projected.records);
    let identity = RepositoryWorktreeIdentity {
        repository_id: REPOSITORY.to_owned(),
        worktree_id: Some(WORKTREE.to_owned()),
    };
    let roots =
        GitBlameAuthority::certified_live_root_candidates(&graph, &identity).expect("latest roots");
    assert_eq!(roots.len(), 2);
    assert_eq!(
        GitBlameAuthority::revalidate_certified_live_root(&graph, &stale),
        Err(QueryError::RepositoryUnavailable)
    );
}

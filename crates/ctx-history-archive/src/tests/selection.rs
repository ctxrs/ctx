use std::collections::BTreeSet;

use super::*;
use ctx_history_index::{CoreEventRangeFilters, CoreEventRangeSelection};

fn event(session: &str, sequence: u64, time: Option<i64>, workspace: Option<&str>) -> CoreRecord {
    let mut event = record(&source(), session, sequence, "synthetic project history");
    event.provider_session_id = Some(session.into());
    event.occurred_at_unix_ms = time;
    if let Some(workspace) = workspace {
        event.content.activity = Some(CoreActivity {
            revision: CORE_ACTIVITY_REVISION,
            provider_call_id: None,
            invocation: None,
            result: None,
            facts: vec![ProviderDeclaredFact {
                kind: LiteralFactKind::SessionCwd,
                value: workspace.into(),
            }],
        });
    }
    event
}

fn query() -> CoreEventRangeSelection {
    CoreEventRangeSelection::with_filters(
        100,
        200,
        CoreEventRangeFilters {
            workspace: Some("/workspace/ALPHA".into()),
            ..CoreEventRangeFilters::default()
        },
    )
    .unwrap()
}

#[test]
fn selection_is_same_event_whole_conversation_and_generation_pinned() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let mut expected = vec![
        event("selected", 1, Some(99), Some("/workspace/beta")),
        event("selected", 2, Some(100), Some("/workspace/alpha")),
        event("selected", 3, Some(199), None),
        event("selected", 4, Some(200), Some("/workspace/alpha")),
        event("selected", 5, None, Some("/workspace/alpha")),
    ];
    expected[1].content.discovery_exclusion = Some(CoreDiscoveryExclusion::CtxRetrievalDerived);
    expected[1]
        .content
        .activity
        .as_mut()
        .unwrap()
        .facts
        .push(ProviderDeclaredFact {
            kind: LiteralFactKind::ToolWorkdir,
            value: "/workspace/other-tool".into(),
        });
    let mut all = expected.clone();
    all.extend([
        event("crossed", 6, Some(50), Some("/workspace/alpha")),
        event("crossed", 7, Some(150), Some("/workspace/beta")),
        event("sibling", 8, Some(150), Some("/workspace/beta")),
        event("untimed", 9, None, Some("/workspace/alpha")),
    ]);
    publish(&root.join("search/lexical"), &all, 1);
    let plan = plan_export(&root, identity(), &Selection::default(), &query()).unwrap();
    let preview = plan.preview();
    assert!(preview.selection_complete);
    assert_eq!(preview.selected_conversations, 1);
    let scope = &preview.scope;
    assert_eq!((scope.matched_records, scope.retained_records), (1, 5));
    assert_eq!(
        (
            scope.records_before_window,
            scope.records_after_window,
            scope.untimed_records
        ),
        (1, 1, 1)
    );
    assert_eq!(
        (
            scope.records_without_workspace,
            scope.records_outside_workspace,
            scope.records_with_other_workspaces
        ),
        (1, 1, 2)
    );
    let conversation = &preview.conversations[0];
    assert_eq!(
        conversation.ctx_session_id,
        expected[0].session_id.as_uuid().to_string()
    );
    assert_eq!(
        (
            conversation.first_occurred_at_unix_ms,
            conversation.last_occurred_at_unix_ms
        ),
        (Some(99), Some(200))
    );
    assert!(conversation
        .workspace_values
        .iter()
        .any(|value| value.value == "/workspace/other-tool" && !value.matches_workspace));
    let generation = preview.generation_id.clone();
    // A later generation cannot change membership or bytes of this plan.
    publish(
        &root.join("search/lexical"),
        &[event("later", 10, Some(150), Some("/workspace/alpha"))],
        2,
    );
    let archive = temp.path().join("selected");
    let receipt = plan.export(&archive).unwrap();
    assert_eq!(receipt.manifest.generation, generation);
    assert!(receipt.manifest.selected_subset);
    expected.sort_by_key(|record| record.event_id.digest());
    assert_eq!(archive_records(&archive), expected);

    let restored = temp.path().join("restored");
    restore(&archive, &restored, &options()).unwrap();
    let plan = plan_export(&restored, identity(), &Selection::default(), &query()).unwrap();
    let reexport = temp.path().join("reexport");
    let again = plan.export(&reexport).unwrap();
    assert_eq!(again.manifest.identity, identity());
    assert_eq!(
        again.manifest.inventory_sha256,
        receipt.manifest.inventory_sha256
    );
    assert_eq!(archive_records(&reexport), expected);
    assert_eq!(
        restore(&reexport, &restored, &options())
            .unwrap()
            .unchanged_members,
        1
    );
}

#[test]
fn empty_intersection_and_interrupted_selection_never_publish_all_history() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let record = event("session", 1, Some(150), Some("/workspace/alpha"));
    publish(&root.join("search/lexical"), &[record], 1);
    let plan = plan_export(
        &root,
        identity(),
        &Selection {
            sessions: ["0".repeat(64)].into(),
            ..Selection::default()
        },
        &query(),
    )
    .unwrap();
    assert!(plan.preview().selection_complete);
    assert_eq!(plan.preview().selected_conversations, 0);
    let destination = temp.path().join("empty");
    assert!(plan
        .export(&destination)
        .unwrap_err()
        .to_string()
        .contains("no matching conversations"));
    assert!(!destination.exists());
    let mut calls = 0;
    let result =
        plan_export_with_control(&root, identity(), &Selection::default(), &query(), || {
            calls += 1;
            if calls == 3 {
                Err(invalid("interrupted"))
            } else {
                Ok(())
            }
        });
    assert!(matches!(result, Err(ArchiveError::Invalid(message)) if message == "interrupted"));
    assert!(!destination.exists());
}

#[test]
fn interrupted_selection_checks_control_inside_a_single_segment_scan() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let records: Vec<_> = (0..20_000)
        .map(|sequence| {
            event(
                "large-cancel",
                sequence,
                Some(150),
                Some("/workspace/alpha"),
            )
        })
        .collect();
    publish(&root.join("search/lexical"), &records, 1);

    let query = CoreEventRangeSelection::all(Default::default()).unwrap();
    let mut calls = 0;
    let result = plan_export_with_control(&root, identity(), &Selection::default(), &query, || {
        calls += 1;
        if calls >= 8 {
            Err(invalid("interrupted"))
        } else {
            Ok(())
        }
    });
    assert!(matches!(result, Err(ArchiveError::Invalid(message)) if message == "interrupted"));
    assert!(calls >= 8);
}

#[test]
fn selection_exceeds_query_default_and_preview_limit_without_limiting_export() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let mut events: Vec<_> = (0..10_001)
        .map(|i| event("large", i, Some(150), Some("/workspace/alpha")))
        .collect();
    events.extend((0..100).map(|i| {
        event(
            &format!("conversation-{i}"),
            i + 10_001,
            Some(150),
            Some("/workspace/alpha"),
        )
    }));
    publish(&root.join("search/lexical"), &events, 1);
    let plan = plan_export(&root, identity(), &Selection::default(), &query()).unwrap();
    let preview = plan.preview();
    assert_eq!(preview.selected_conversations, 101);
    assert_eq!(preview.scope.matched_records, 10_101);
    assert_eq!(preview.conversations.len(), 100);
    assert!(preview.conversations_truncated && preview.selection_complete);
    let receipt = plan.export(&temp.path().join("selected")).unwrap();
    assert_eq!(
        (receipt.manifest.members, receipt.manifest.records),
        (101, 10_101)
    );
}

#[test]
fn mixed_origin_selection_preserves_declared_identity() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("native");
    publish(
        &root.join("search/lexical"),
        &[event("one", 1, Some(150), Some("/workspace/alpha"))],
        1,
    );
    let other = ArchiveIdentity {
        origin: "synthetic-machine-b".into(),
        ..identity()
    };
    let restored = temp.path().join("restored");
    for (name, identity) in [("a", identity()), ("b", other.clone())] {
        let path = temp.path().join(name);
        export_data_root(&root, &path, identity.clone(), &Selection::default()).unwrap();
        let mut options = options();
        options.binding.identity = identity;
        restore(&path, &restored, &options).unwrap();
    }
    let plan = plan_export(&restored, identity(), &Selection::default(), &query()).unwrap();
    assert_eq!(plan.preview().selected_conversations, 1);
    assert_eq!(plan.preview().excluded_identities, vec![other]);
    let output = temp.path().join("selected");
    assert_eq!(plan.export(&output).unwrap().manifest.identity, identity());
    assert_eq!(
        archive_records(&output),
        archive_records(&temp.path().join("a"))
    );
}

#[test]
fn preview_exposes_exact_member_bytes_and_identity_digests() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("native");
    let records = vec![event("one", 1, Some(150), Some("/workspace/alpha"))];
    publish(&root.join("search/lexical"), &records, 1);
    let plan = plan_export(&root, identity(), &Selection::default(), &query()).unwrap();
    let conversation = &plan.preview().conversations[0];
    assert_eq!(conversation.core_session_digest.len(), 64);
    assert_eq!(conversation.core_source_digest.len(), 64);
    let output = temp.path().join("export");
    plan.export(&output).unwrap();
    let member = std::fs::read_dir(output.join("members"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::metadata(member.path()).unwrap().len(),
        conversation.member_bytes
    );

    let paged = plan_export_with_pagination(
        &root,
        identity(),
        &Selection::default(),
        &query(),
        1,
        Some(&conversation.core_session_digest),
    )
    .unwrap();
    assert!(paged.preview().conversations.is_empty());
    assert_eq!(paged.preview().member_bytes, conversation.member_bytes);
}

#[test]
fn preview_pagination_partitions_deterministically_without_changing_aggregates() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let records: Vec<_> = (0..5)
        .map(|index| {
            event(
                &format!("page-{index}"),
                index,
                Some(150),
                Some("/workspace/ALPHA"),
            )
        })
        .collect();
    publish(&root.join("search/lexical"), &records, 1);
    let all = CoreEventRangeSelection::all(Default::default()).unwrap();
    let complete = plan_export(&root, identity(), &Selection::default(), &all)
        .unwrap()
        .preview()
        .clone();
    let mut after = None;
    let mut seen = BTreeSet::new();
    let mut pages = 0;
    loop {
        let page = plan_export_with_pagination(
            &root,
            identity(),
            &Selection::default(),
            &all,
            2,
            after.as_deref(),
        )
        .unwrap();
        assert_eq!(
            page.preview().selected_conversations,
            complete.selected_conversations
        );
        assert_eq!(page.preview().member_bytes, complete.member_bytes);
        assert_eq!(
            page.preview().scope.matched_records,
            complete.scope.matched_records
        );
        for conversation in &page.preview().conversations {
            assert!(seen.insert(conversation.core_session_digest.clone()));
        }
        pages += 1;
        match page.preview().next_after.clone() {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen.len(), complete.selected_conversations as usize);
}

#[test]
fn preview_pagination_scales_with_page_size_above_max_limit() {
    use ctx_history_index::test_support::{core_record_decodes, reset_core_record_decodes};

    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let total_sessions = 1_050_u64;
    let events_per_session = 4_u64;
    let mut records = Vec::with_capacity((total_sessions * events_per_session) as usize);
    for session_idx in 0..total_sessions {
        let session_name = format!("scale-{session_idx:04}");
        for seq in 0..events_per_session {
            records.push(event(
                &session_name,
                seq + 1,
                Some(1_000 + (session_idx * 10 + seq) as i64),
                Some("/workspace/alpha"),
            ));
        }
    }
    publish(&root.join("search/lexical"), &records, 1);

    let all = CoreEventRangeSelection::all(Default::default()).unwrap();
    let mut after = None;
    let mut seen = BTreeSet::new();
    let mut summed_member_bytes = 0_u64;
    let mut expected_total_bytes = None;
    let mut pages = 0_usize;
    let mut last_cursor = None;

    loop {
        reset_core_record_decodes();
        let page = plan_export_with_pagination(
            &root,
            identity(),
            &Selection::default(),
            &all,
            500,
            after.as_deref(),
        )
        .unwrap();
        let decodes = core_record_decodes();
        let preview = page.preview();
        assert_eq!(preview.selected_conversations, total_sessions);
        assert_eq!(
            preview.scope.matched_records,
            total_sessions * events_per_session
        );
        assert_eq!(
            preview.scope.retained_records,
            total_sessions * events_per_session
        );
        assert!(
            decodes <= preview.conversations.len(),
            "page {pages} decoded {decodes} stored Core records for {} conversations",
            preview.conversations.len()
        );
        if let Some(expected) = expected_total_bytes {
            assert_eq!(preview.member_bytes, expected);
        } else {
            expected_total_bytes = Some(preview.member_bytes);
        }
        for conversation in &preview.conversations {
            assert!(seen.insert(conversation.core_session_digest.clone()));
            summed_member_bytes += conversation.member_bytes;
            last_cursor = Some(conversation.core_session_digest.clone());
        }
        pages += 1;
        match preview.next_after.clone() {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }

    assert_eq!(pages, 3);
    assert_eq!(seen.len(), total_sessions as usize);
    assert_eq!(summed_member_bytes, expected_total_bytes.unwrap());

    reset_core_record_decodes();
    let tail = plan_export_with_pagination(
        &root,
        identity(),
        &Selection::default(),
        &all,
        500,
        last_cursor.as_deref(),
    )
    .unwrap();
    assert!(tail.preview().conversations.is_empty());
    assert_eq!(tail.preview().selected_conversations, total_sessions);
    assert_eq!(tail.preview().member_bytes, expected_total_bytes.unwrap());
    assert_eq!(
        core_record_decodes(),
        0,
        "empty tail page must not decode stored Core records"
    );
}

#[test]
fn filtered_and_explicit_session_previews_preserve_workspace_order_truncation_and_decode_bounds() {
    use ctx_history_index::test_support::{core_record_decodes, reset_core_record_decodes};

    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let mut records = Vec::new();
    for session_idx in 0..300_u64 {
        let name = format!("bg-{session_idx:03}");
        records.push(event(&name, 1, Some(150), Some("/workspace/other")));
        records.push(event(&name, 2, Some(160), Some("/workspace/other")));
    }

    // Target session with 10 distinct workspaces (including 2 on the same non-first event
    // in reverse alphabetical order) to verify exact order and 8-entry truncation.
    let mut target_events = Vec::new();
    for seq in 1..=9_u64 {
        let ws = format!("/workspace/ws-{:02}", 10 - seq);
        let mut rec = event("rich-target", seq, Some(100 + seq as i64 * 10), Some(&ws));
        if seq == 2 {
            rec.content
                .activity
                .as_mut()
                .unwrap()
                .facts
                .push(ProviderDeclaredFact {
                    kind: LiteralFactKind::ToolWorkdir,
                    value: "/workspace/alpha-match".into(),
                });
        }
        target_events.push(rec);
    }
    let target_digest = crate::hex(&target_events[0].session_id.digest());
    records.extend(target_events);
    publish(&root.join("search/lexical"), &records, 1);

    let filtered_query = CoreEventRangeSelection::with_filters(
        110,
        150,
        CoreEventRangeFilters {
            workspace: Some("/workspace/ALPHA".into()),
            ..CoreEventRangeFilters::default()
        },
    )
    .unwrap();

    reset_core_record_decodes();
    let filtered = plan_export_with_pagination(
        &root,
        identity(),
        &Selection::default(),
        &filtered_query,
        10,
        None,
    )
    .unwrap();
    // 1 decode for earliest event + 1 tie-break decode for seq 2 (which introduces 2 values).
    assert!(
        core_record_decodes() <= 2,
        "filtered preview decoded {} stored records for 1 selected conversation",
        core_record_decodes()
    );
    let conv = &filtered.preview().conversations[0];
    assert_eq!(filtered.preview().selected_conversations, 1);
    assert_eq!(conv.core_session_digest, target_digest);
    assert!(conv.workspace_values_truncated);
    assert_eq!(conv.workspace_values.len(), 8);
    assert_eq!(conv.workspace_values[0].value, "/workspace/ws-09");
    assert_eq!(conv.workspace_values[1].value, "/workspace/ws-08");
    assert_eq!(conv.workspace_values[2].value, "/workspace/alpha-match");
    assert!(conv.workspace_values[2].matches_workspace);
    assert_eq!(conv.scope.matched_records, 1);
    assert_eq!(conv.scope.retained_records, 9);

    // Explicit --session selection on a 301-session index takes the sparse postings path.
    let all = CoreEventRangeSelection::all(Default::default()).unwrap();
    let explicit = Selection {
        sessions: [target_digest.clone()].into(),
        ..Selection::default()
    };
    reset_core_record_decodes();
    let sparse = plan_export_with_pagination(&root, identity(), &explicit, &all, 10, None).unwrap();
    assert!(
        core_record_decodes() <= 2,
        "explicit session preview decoded {} stored records",
        core_record_decodes()
    );
    assert_eq!(sparse.preview().selected_conversations, 1);
    assert_eq!(
        sparse.preview().conversations[0].member_bytes,
        conv.member_bytes
    );
}

#[test]
fn workspace_preview_counts_distinct_values_once_and_keeps_a_bounded_top_eight() {
    use ctx_history_index::test_support::{core_record_decodes, reset_core_record_decodes};

    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let mut records = Vec::new();
    for sequence in 1..=8_u64 {
        records.push(event(
            "exact-eight",
            sequence,
            Some(100 + sequence as i64),
            Some(&format!("/workspace/small-{sequence:02}")),
        ));
    }
    let mut first_large = event("many-workspaces", 1, Some(100), Some("/workspace/large-00"));
    for index in 1..10 {
        first_large
            .content
            .activity
            .as_mut()
            .unwrap()
            .facts
            .push(ProviderDeclaredFact {
                kind: LiteralFactKind::Project,
                value: format!("/workspace/large-{index:02}"),
            });
    }
    records.push(first_large);
    for sequence in 2..=50_u64 {
        records.push(event(
            "many-workspaces",
            sequence,
            Some(100 + sequence as i64),
            Some(&format!("/workspace/later-{sequence:02}")),
        ));
    }
    publish(&root.join("search/lexical"), &records, 1);

    let query = CoreEventRangeSelection::all(Default::default()).unwrap();
    reset_core_record_decodes();
    let preview = plan_export(&root, identity(), &Selection::default(), &query).unwrap();
    assert!(core_record_decodes() <= 4);
    let exact_eight = preview
        .preview()
        .conversations
        .iter()
        .find(|conversation| conversation.provider_session_id.as_deref() == Some("exact-eight"))
        .unwrap();
    assert!(!exact_eight.workspace_values_truncated);
    assert_eq!(exact_eight.workspace_values.len(), 8);
    let many = preview
        .preview()
        .conversations
        .iter()
        .find(|conversation| conversation.provider_session_id.as_deref() == Some("many-workspaces"))
        .unwrap();
    assert!(many.workspace_values_truncated);
    assert_eq!(
        many.workspace_values
            .iter()
            .map(|value| value.value.as_str())
            .collect::<Vec<_>>(),
        (0..8)
            .map(|index| format!("/workspace/large-{index:02}"))
            .collect::<Vec<_>>()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
}

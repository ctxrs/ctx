use super::*;

#[test]
fn empty_full_rebuild_transition_continues_to_a_sequenced_boundary() -> Result<()> {
    let fixture = Fixture::new(1)?;
    let index = fixture.publish("bounded-empty-full-rebuild", &[])?;
    let mut store = open_store(&fixture.semantic_path)?;
    store.record_flat_model_contract_reset()?;
    let mut sequences = Vec::new();

    let outcome = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &index,
            &mut CoreBuilder::default(),
            &mut MarkerEmbedder::default(),
            &mut || Ok(()),
            &mut |sequence| {
                sequences.push(sequence);
                Ok(())
            },
        )?;

    assert!(outcome.ready());
    assert!(!outcome.work_remaining());
    assert_eq!(outcome.semantic_progress_sequence(), Some(1));
    assert_eq!(sequences, vec![1]);
    Ok(())
}

#[test]
fn one_durable_boundary_per_call_resumes_a_multi_page_source() -> Result<()> {
    let fixture = Fixture::new(1)?;
    let record_count = source_event_page_limit(semantic_model_contract()) + 1;
    let index = fixture.publish(
        "bounded-multi-page",
        &[(0, bodies("bounded", record_count))],
    )?;
    let mut store = open_store(&fixture.semantic_path)?;
    let mut builder = CoreBuilder::default();
    let mut embedder = MarkerEmbedder::default();
    let mut sequences = Vec::new();

    let first = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &index,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |sequence| {
                sequences.push(sequence);
                Ok(())
            },
        )?;
    assert!(!first.ready());
    assert!(first.work_remaining());
    assert_eq!(first.semantic_progress_sequence(), Some(1));
    assert_eq!(
        first.records_decoded(),
        source_event_page_limit(semantic_model_contract())
    );
    assert_eq!(
        builder.calls.len(),
        source_event_page_limit(semantic_model_contract())
    );
    assert_eq!(sequences, vec![1]);

    let second = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &index,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |sequence| {
                sequences.push(sequence);
                Ok(())
            },
        )?;
    assert!(!second.ready());
    assert!(second.work_remaining());
    assert_eq!(second.semantic_progress_sequence(), Some(2));
    assert_eq!(second.records_decoded(), 1);
    assert_eq!(builder.calls.len(), record_count);
    assert_eq!(sequences, vec![1, 2]);

    let third = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &index,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |sequence| {
                sequences.push(sequence);
                Ok(())
            },
        )?;
    assert!(!third.ready());
    assert!(third.work_remaining());
    assert_eq!(third.semantic_progress_sequence(), Some(3));
    assert_eq!(third.records_decoded(), 0);
    assert_eq!(builder.calls.len(), record_count);
    assert_eq!(sequences, vec![1, 2, 3]);

    let fourth = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &index,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |sequence| {
                sequences.push(sequence);
                Ok(())
            },
        )?;
    assert!(fourth.ready());
    assert!(!fourth.work_remaining());
    assert_eq!(fourth.semantic_progress_sequence(), Some(4));
    assert_eq!(builder.calls.len(), record_count);
    assert_eq!(sequences, vec![1, 2, 3, 4]);
    Ok(())
}

#[test]
fn ordinary_reconciliation_still_drains_a_multi_page_source() -> Result<()> {
    let fixture = Fixture::new(1)?;
    let record_count = source_event_page_limit(semantic_model_contract()) + 1;
    let index = fixture.publish(
        "ordinary-multi-page",
        &[(0, bodies("ordinary", record_count))],
    )?;
    let mut store = open_store(&fixture.semantic_path)?;
    let mut builder = CoreBuilder::default();
    let mut embedder = MarkerEmbedder::default();

    let outcome = store.reconcile_source_backed_index(&index, &mut builder, &mut embedder)?;

    assert!(outcome.ready());
    assert!(!outcome.work_remaining());
    assert_eq!(outcome.semantic_progress_sequence(), Some(4));
    assert_eq!(outcome.records_decoded(), record_count);
    assert_eq!(builder.calls.len(), record_count);
    Ok(())
}

#[test]
fn bounded_reconciliation_stops_at_budget_yields_on_demand_and_reports_source_counts() -> Result<()>
{
    let fixture = Fixture::new(4)?;
    let index = fixture.publish(
        "bounded-drain-counts",
        &[
            (0, bodies("alpha", 1)),
            (1, bodies("beta", 1)),
            (2, bodies("gamma", 1)),
            (3, bodies("delta", 1)),
        ],
    )?;
    let mut store = open_store(&fixture.semantic_path)?;
    let mut builder = CoreBuilder::default();
    let mut embedder = MarkerEmbedder::default();

    let mut progress_updates = Vec::new();
    let first = store.reconcile_source_backed_index_with_budget_and_progress_details(
        &index,
        &mut builder,
        &mut embedder,
        &mut || Ok(()),
        &mut |update| {
            progress_updates.push(update);
            Ok(())
        },
        SourceBackedReconciliationBudget {
            max_boundaries: 2,
            max_duration: std::time::Duration::from_secs(60),
        },
        &mut || false,
    )?;
    assert!(!first.ready());
    assert!(first.work_remaining());
    assert_eq!(progress_updates.len(), 2);
    assert_eq!(first.sources_completed(), Some(1));
    assert_eq!(first.sources_total(), Some(4));

    let mut yielded_updates = Vec::new();
    let yielded = store.reconcile_source_backed_index_with_budget_and_progress_details(
        &index,
        &mut builder,
        &mut embedder,
        &mut || Ok(()),
        &mut |update| {
            yielded_updates.push(update);
            Ok(())
        },
        SourceBackedReconciliationBudget {
            max_boundaries: 100,
            max_duration: std::time::Duration::from_secs(60),
        },
        &mut || true,
    )?;
    assert!(!yielded.ready());
    assert!(yielded.work_remaining());
    assert_eq!(yielded_updates.len(), 1);

    let mut final_outcome = None;
    for _ in 0..20 {
        let next = store.reconcile_source_backed_index_with_budget_and_progress_details(
            &index,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |_| Ok(()),
            SourceBackedReconciliationBudget {
                max_boundaries: 4,
                max_duration: std::time::Duration::from_secs(60),
            },
            &mut || false,
        )?;
        if next.ready() {
            final_outcome = Some(next);
            break;
        }
    }
    let finished = final_outcome.ok_or_else(|| anyhow!("bounded reconciliation did not finish"))?;
    assert_eq!(finished.sources_completed(), Some(4));
    assert_eq!(finished.sources_total(), Some(4));
    assert_eq!(active_events(&store)?, 4);
    Ok(())
}

#[test]
fn active_source_staging_carries_over_across_core_generation_advances_without_reembedding(
) -> Result<()> {
    let fixture = Fixture::new(3)?;
    let page_limit = source_event_page_limit(semantic_model_contract());
    let multi_page_count = page_limit + 1;
    let g1 = fixture.publish(
        "carryover-g1",
        &[
            (0, bodies("multi-page-stable", multi_page_count)),
            (1, bodies("other-v1", 1)),
        ],
    )?;
    let g2 = fixture.publish(
        "carryover-g2",
        &[
            (0, bodies("multi-page-stable", multi_page_count)),
            (1, bodies("other-v2", 1)),
        ],
    )?;
    let g3 = fixture.publish(
        "carryover-g3",
        &[
            (0, bodies("multi-page-stable", multi_page_count)),
            (1, bodies("other-v2", 1)),
            (2, bodies("added-in-g3", 1)),
        ],
    )?;

    let mut store = open_store(&fixture.semantic_path)?;
    let mut builder = CoreBuilder::default();
    let mut embedder = MarkerEmbedder::default();

    // Boundary 1 on G1: stages page 1 of source 0 (not yet finalized).
    let b1 = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &g1,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |_| Ok(()),
        )?;
    assert!(!b1.ready());
    assert_eq!(b1.records_embedded(), page_limit);

    // Core advances to G2 (source 1 changed; source 0 unchanged).
    // Boundary 1 on G2 must resume source 0 at page 2 without re-embedding page 1.
    let b2 = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &g2,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |_| Ok(()),
        )?;
    assert!(!b2.ready());
    assert_eq!(b2.records_embedded(), 1);
    assert_eq!(builder.calls.len(), multi_page_count);

    // Core advances again to G3 (source 2 added; source 0 still unchanged and scan-complete).
    // Boundary 1 on G3 must finalize source 0 into Flat without re-embedding a single record.
    let b3 = store
        .reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
            &g3,
            &mut builder,
            &mut embedder,
            &mut || Ok(()),
            &mut |_| Ok(()),
        )?;
    assert!(!b3.ready());
    assert_eq!(b3.records_embedded(), 0);
    assert_eq!(b3.sources_completed(), Some(1));
    assert_eq!(b3.sources_total(), Some(3));
    assert_eq!(builder.calls.len(), multi_page_count);

    // Finish remaining sources on G3 cleanly (sources 1 and 2 only; source 0 already receipted).
    let finished = store.reconcile_source_backed_index(&g3, &mut builder, &mut embedder)?;
    assert!(finished.ready());
    assert_eq!(finished.sources_completed(), Some(3));
    assert_eq!(finished.sources_total(), Some(3));
    assert_eq!(finished.records_embedded(), 2);
    assert_eq!(builder.calls.len(), multi_page_count + 2);
    assert_eq!(active_events(&store)?, multi_page_count + 2);
    Ok(())
}

#[test]
fn populated_full_rebuild_transition_under_bounded_and_one_completes_without_stale_generation(
) -> Result<()> {
    for use_bounded in [true, false] {
        let fixture = Fixture::new(2)?;
        let index = fixture.publish(
            if use_bounded {
                "populated-full-rebuild-bounded"
            } else {
                "populated-full-rebuild-one"
            },
            &[(0, bodies("alpha", 2)), (1, bodies("beta", 2))],
        )?;
        let mut store = open_store(&fixture.semantic_path)?;
        let mut builder = CoreBuilder::default();
        let mut embedder = MarkerEmbedder::default();

        // Populate Flat with active base segments and source receipts first.
        let initial = store.reconcile_source_backed_index(&index, &mut builder, &mut embedder)?;
        assert!(initial.ready());
        assert_eq!(active_events(&store)?, 4);

        // Trigger a full rebuild while Flat is non-empty, forcing a deletion
        // page followed by `finish_reconciliation_view_coordinated` ->
        // `compact_coordinated` -> immediate target-source reconciliation.
        store.record_flat_model_contract_reset()?;

        let mut converged = false;
        for _ in 0..16 {
            let outcome = if use_bounded {
                store.reconcile_source_backed_index_with_budget_and_progress_details(
                    &index,
                    &mut builder,
                    &mut embedder,
                    &mut || Ok(()),
                    &mut |_| Ok(()),
                    SourceBackedReconciliationBudget {
                        max_boundaries: 16,
                        max_duration: std::time::Duration::from_secs(60),
                    },
                    &mut || false,
                )?
            } else {
                store.reconcile_source_backed_index_one_durable_boundary_with_progress_details(
                    &index,
                    &mut builder,
                    &mut embedder,
                    &mut || Ok(()),
                    &mut |_| Ok(()),
                )?
            };
            if outcome.ready() {
                assert_eq!(outcome.sources_completed(), Some(2));
                assert_eq!(outcome.sources_total(), Some(2));
                converged = true;
                break;
            }
        }
        assert!(
            converged,
            "populated full rebuild did not converge (bounded={use_bounded})"
        );
        assert_eq!(active_events(&store)?, 4);
    }
    Ok(())
}

#[test]
fn post_crash_source_finalization_resume_does_not_double_count_completed_source() -> Result<()> {
    let fixture = Fixture::new(2)?;
    let index = fixture.publish(
        "post-crash-no-double-count",
        &[(0, bodies("alpha", 1)), (1, bodies("beta", 1))],
    )?;
    let mut store = open_store(&fixture.semantic_path)?;
    let mut builder = CoreBuilder::default();
    let mut embedder = MarkerEmbedder::default();

    // Stage source 0's single page (scan completes).
    let staged = store.reconcile_source_backed_index_one_durable_boundary_with_progress_details(
        &index,
        &mut builder,
        &mut embedder,
        &mut || Ok(()),
        &mut |_| Ok(()),
    )?;
    assert!(!staged.ready());

    // Fail right after Flat commits source 0's receipt, leaving frontier still
    // pointing at source 0 with `source_scan_complete == true`.
    store.flat.fail_after_source_publication_commit_once();
    let injected = store.reconcile_source_backed_index_one_durable_boundary_with_progress_details(
        &index,
        &mut builder,
        &mut embedder,
        &mut || Ok(()),
        &mut |_| Ok(()),
    );
    assert!(injected.is_err());

    // Resume: `states` already counts source 0 as completed, so the progress
    // callback must report 1 / 2 (never transiently 2 / 2).
    let mut updates = Vec::new();
    let resumed = store.reconcile_source_backed_index_one_durable_boundary_with_progress_details(
        &index,
        &mut builder,
        &mut embedder,
        &mut || Ok(()),
        &mut |update| {
            updates.push(update);
            Ok(())
        },
    )?;
    assert!(!resumed.ready());
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].sources_completed, 1);
    assert_eq!(updates[0].sources_total, 2);
    Ok(())
}

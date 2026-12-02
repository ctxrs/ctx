use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use ctx_history_index::VerifiedIndex;

use super::{
    advance_frontier_progress, count_completed_sources, merge_outcome, source_projection_states,
    validate_generation, SemanticBatchEmbedder, SemanticDocumentBuilder, SemanticVectorStore,
    SemanticVectorStoreError, SourceBackedSemanticGeneration, SourceBackedSemanticOutcome,
    SourceBackedSemanticProgress, SourceProjectionFrontier, SourceProjectionWorkers,
    SourceTraversalPhase, FULL_REBUILD_STATE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceBackedReconciliationBudget {
    pub max_boundaries: usize,
    pub max_duration: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceBackedReconciliationBoundaryLimit {
    Unbounded,
    One,
    Bounded(SourceBackedReconciliationBudget),
}

impl SourceBackedReconciliationBoundaryLimit {
    pub(super) fn exhausted_by(
        self,
        outcome: &SourceBackedSemanticOutcome,
        completed_boundaries: &mut usize,
        started: Instant,
        should_yield: &mut dyn FnMut() -> bool,
    ) -> bool {
        match self {
            Self::Unbounded => false,
            Self::One => outcome.semantic_progress_sequence().is_some(),
            Self::Bounded(budget) => {
                if outcome.semantic_progress_sequence().is_none() {
                    return false;
                }
                *completed_boundaries = completed_boundaries.saturating_add(1);
                *completed_boundaries >= budget.max_boundaries
                    || started.elapsed() >= budget.max_duration
                    || should_yield()
            }
        }
    }

    pub(super) fn stops_after_full_rebuild(self, outcome: &SourceBackedSemanticOutcome) -> bool {
        // When a full-rebuild deletion page returns a progress sequence,
        // `FULL_REBUILD_STATE` is still active on disk and must never fall
        // through into target-source reconciliation.
        self == Self::Unbounded || outcome.semantic_progress_sequence().is_some()
    }
}

impl SemanticVectorStore {
    /// Reconciles one pinned Core generation and reports each durable semantic
    /// boundary before continuing with later source pages. The sequence is
    /// owned by the durable frontier/acknowledgement, not by this callback.
    pub fn reconcile_source_backed_index_with_checkpoint_and_progress(
        &mut self,
        index: &VerifiedIndex,
        builder: &mut dyn SemanticDocumentBuilder,
        embedder: &mut dyn SemanticBatchEmbedder,
        checkpoint: &mut dyn FnMut() -> Result<()>,
        progress: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<SourceBackedSemanticOutcome> {
        self.reconcile_source_backed_index_with_boundary_limit(
            index,
            builder,
            embedder,
            checkpoint,
            &mut |update| progress(update.sequence),
            SourceBackedReconciliationBoundaryLimit::Unbounded,
            &mut || false,
        )
    }

    /// Reconciles at most one durable source-backed semantic progress boundary
    /// for the exact pinned Core generation.
    ///
    /// A page or source-finalization boundary returns a successful not-ready
    /// outcome with work remaining. A generation-acknowledgement boundary
    /// returns a successful ready outcome. Traversal-only state changes do not
    /// consume the boundary budget.
    pub fn reconcile_source_backed_index_one_durable_boundary_with_checkpoint_and_progress(
        &mut self,
        index: &VerifiedIndex,
        builder: &mut dyn SemanticDocumentBuilder,
        embedder: &mut dyn SemanticBatchEmbedder,
        checkpoint: &mut dyn FnMut() -> Result<()>,
        progress: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<SourceBackedSemanticOutcome> {
        self.reconcile_source_backed_index_with_boundary_limit(
            index,
            builder,
            embedder,
            checkpoint,
            &mut |update| progress(update.sequence),
            SourceBackedReconciliationBoundaryLimit::One,
            &mut || false,
        )
    }

    /// Reconciles at most one durable semantic progress boundary while
    /// reporting exact completed/total source counts alongside the sequence.
    pub fn reconcile_source_backed_index_one_durable_boundary_with_progress_details(
        &mut self,
        index: &VerifiedIndex,
        builder: &mut dyn SemanticDocumentBuilder,
        embedder: &mut dyn SemanticBatchEmbedder,
        checkpoint: &mut dyn FnMut() -> Result<()>,
        progress: &mut dyn FnMut(SourceBackedSemanticProgress) -> Result<()>,
    ) -> Result<SourceBackedSemanticOutcome> {
        self.reconcile_source_backed_index_with_boundary_limit(
            index,
            builder,
            embedder,
            checkpoint,
            progress,
            SourceBackedReconciliationBoundaryLimit::One,
            &mut || false,
        )
    }

    /// Reconciles source-backed semantic work within a bounded boundary and
    /// wall-clock budget, yielding after any durable boundary once the budget
    /// is exhausted or `should_yield` returns `true`.
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_source_backed_index_with_budget_and_progress_details(
        &mut self,
        index: &VerifiedIndex,
        builder: &mut dyn SemanticDocumentBuilder,
        embedder: &mut dyn SemanticBatchEmbedder,
        checkpoint: &mut dyn FnMut() -> Result<()>,
        progress: &mut dyn FnMut(SourceBackedSemanticProgress) -> Result<()>,
        budget: SourceBackedReconciliationBudget,
        should_yield: &mut dyn FnMut() -> bool,
    ) -> Result<SourceBackedSemanticOutcome> {
        self.reconcile_source_backed_index_with_boundary_limit(
            index,
            builder,
            embedder,
            checkpoint,
            progress,
            SourceBackedReconciliationBoundaryLimit::Bounded(budget),
            should_yield,
        )
    }

    #[allow(clippy::too_many_arguments)] // Authority/progress hooks and the turn budget are independent controls.
    fn reconcile_source_backed_index_with_boundary_limit(
        &mut self,
        index: &VerifiedIndex,
        builder: &mut dyn SemanticDocumentBuilder,
        embedder: &mut dyn SemanticBatchEmbedder,
        checkpoint: &mut dyn FnMut() -> Result<()>,
        progress: &mut dyn FnMut(SourceBackedSemanticProgress) -> Result<()>,
        boundary_limit: SourceBackedReconciliationBoundaryLimit,
        should_yield: &mut dyn FnMut() -> bool,
    ) -> Result<SourceBackedSemanticOutcome> {
        let work_before = self.flat.work_stats();
        let generation =
            SourceBackedSemanticGeneration::from_verified_index(index, self.contract())?;
        let mut outcome = self.reconcile_source_backed_generation_with_checkpoint(
            index,
            &generation,
            builder,
            embedder,
            checkpoint,
            progress,
            boundary_limit,
            should_yield,
        )?;
        let work = self.flat.work_since(work_before);
        outcome.vectors_touched = work.vectors_touched;
        outcome.vector_bytes_touched = work.vector_bytes_touched;
        outcome.metadata_records_touched = work.metadata_records_touched;
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)] // Authority/progress hooks and the boundary budget are independent controls.
    pub(super) fn reconcile_source_backed_generation_with_checkpoint(
        &mut self,
        index: &VerifiedIndex,
        generation: &SourceBackedSemanticGeneration,
        builder: &mut dyn SemanticDocumentBuilder,
        embedder: &mut dyn SemanticBatchEmbedder,
        checkpoint: &mut dyn FnMut() -> Result<()>,
        progress: &mut dyn FnMut(SourceBackedSemanticProgress) -> Result<()>,
        boundary_limit: SourceBackedReconciliationBoundaryLimit,
        should_yield: &mut dyn FnMut() -> bool,
    ) -> Result<SourceBackedSemanticOutcome> {
        validate_generation(generation)?;
        if generation.core_generation_id != index.generation_id() {
            return Err(anyhow!(
                "source-backed semantic target does not match its pinned Core index"
            ));
        }
        let sources_total = u64::try_from(generation.sources.len()).unwrap_or(u64::MAX);
        self.flat
            .begin_source_generation_view()
            .map_err(anyhow::Error::new)?;
        let result = (|| {
            self.recover_lost_flat_publication()?;
            let full_rebuild_pending = self.full_rebuild_pending()?;
            if !full_rebuild_pending
                && self
                    .acknowledged_source_projection(
                        &generation.core_generation_id,
                        None,
                        Some(&generation.contract_fingerprint),
                        Some(&generation.semantic_policy_fingerprint),
                        false,
                    )?
                    .is_some()
            {
                return Ok(SourceBackedSemanticOutcome {
                    ready: true,
                    sources_completed: Some(sources_total),
                    sources_total: Some(sources_total),
                    ..SourceBackedSemanticOutcome::default()
                });
            }

            let started = Instant::now();
            let mut completed_boundaries = 0_usize;
            let mut frontier = self.begin_or_resume_source_generation(generation)?;
            if full_rebuild_pending {
                let mut rebuild_progress = |sequence| {
                    progress(SourceBackedSemanticProgress {
                        sequence,
                        sources_completed: 0,
                        sources_total,
                    })
                };
                if let Some(mut outcome) =
                    self.reconcile_pending_full_rebuild(&mut frontier, &mut rebuild_progress)?
                {
                    outcome.sources_completed = Some(0);
                    outcome.sources_total = Some(sources_total);
                    if boundary_limit.stops_after_full_rebuild(&outcome) {
                        return Ok(outcome);
                    }
                }
            }
            let mut states =
                source_projection_states(self.flat.source_states().map_err(anyhow::Error::new)?);
            let mut sources_completed = count_completed_sources(generation, &states);
            let mut workers = SourceProjectionWorkers { builder, embedder };
            let mut total = SourceBackedSemanticOutcome::default();
            loop {
                let next = if let Some(source_identity_digest) =
                    frontier.active_source_identity_digest.clone()
                {
                    if frontier.removing_source {
                        let mut report = |sequence| {
                            progress(SourceBackedSemanticProgress {
                                sequence,
                                sources_completed,
                                sources_total,
                            })
                        };
                        self.reconcile_removed_source(
                            &mut frontier,
                            &source_identity_digest,
                            &mut states,
                            checkpoint,
                            &mut report,
                        )?
                    } else {
                        let source =
                            generation.source(&source_identity_digest).ok_or_else(|| {
                                SemanticVectorStoreError::reset_required(
                                    "active semantic source is absent from its pinned Core generation",
                                )
                            })?;
                        if frontier.source_scan_complete {
                            let already_completed = states
                                .get(source.aggregate.source_identity_digest())
                                .and_then(Option::as_ref)
                                .is_some_and(|receipt| {
                                    super::source_receipt_matches(
                                        receipt,
                                        source,
                                        &generation.contract_fingerprint,
                                        &generation.semantic_policy_fingerprint,
                                    )
                                });
                            let next_completed = if already_completed {
                                sources_completed
                            } else {
                                sources_completed.saturating_add(1).min(sources_total)
                            };
                            let mut report = |sequence| {
                                progress(SourceBackedSemanticProgress {
                                    sequence,
                                    sources_completed: next_completed,
                                    sources_total,
                                })
                            };
                            let finished = self.finish_active_source(
                                &mut frontier,
                                source,
                                &mut states,
                                checkpoint,
                                &mut report,
                            )?;
                            if finished.semantic_progress_sequence().is_some() {
                                sources_completed = count_completed_sources(generation, &states);
                            }
                            finished
                        } else {
                            let mut report = |sequence| {
                                progress(SourceBackedSemanticProgress {
                                    sequence,
                                    sources_completed,
                                    sources_total,
                                })
                            };
                            self.reconcile_source_page(
                                index,
                                &mut frontier,
                                source,
                                generation,
                                &mut workers,
                                checkpoint,
                                &mut report,
                            )?
                        }
                    }
                } else {
                    match frontier.source_traversal_phase {
                        SourceTraversalPhase::RemovingStaleSources => {
                            let mut report = |sequence| {
                                progress(SourceBackedSemanticProgress {
                                    sequence,
                                    sources_completed,
                                    sources_total,
                                })
                            };
                            self.reconcile_next_stale_source(
                                &mut frontier,
                                generation,
                                &mut states,
                                checkpoint,
                                &mut report,
                            )?
                        }
                        SourceTraversalPhase::ReconcilingSources => {
                            let mut report = |sequence| {
                                progress(SourceBackedSemanticProgress {
                                    sequence,
                                    sources_completed,
                                    sources_total,
                                })
                            };
                            self.reconcile_next_target_source(
                                index,
                                &mut frontier,
                                generation,
                                &mut workers,
                                &mut states,
                                checkpoint,
                                &mut report,
                            )?
                        }
                        SourceTraversalPhase::Finalizing => {
                            let mut report = |sequence| {
                                progress(SourceBackedSemanticProgress {
                                    sequence,
                                    sources_completed: sources_total,
                                    sources_total,
                                })
                            };
                            let finished = self.finish_source_generation(
                                &frontier,
                                generation,
                                &states,
                                checkpoint,
                                &mut report,
                            )?;
                            merge_outcome(&mut total, finished);
                            total.work_remaining = false;
                            total.sources_completed = Some(sources_total);
                            total.sources_total = Some(sources_total);
                            return Ok(total);
                        }
                    }
                };
                let boundary_exhausted = boundary_limit.exhausted_by(
                    &next,
                    &mut completed_boundaries,
                    started,
                    should_yield,
                );
                merge_outcome(&mut total, next);
                if boundary_exhausted {
                    total.sources_completed = Some(sources_completed);
                    total.sources_total = Some(sources_total);
                    return Ok(total);
                }
            }
        })();
        let end = self
            .flat
            .end_source_generation_view()
            .map_err(anyhow::Error::new);
        match (result, end) {
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Ok(outcome), Ok(())) => {
                if outcome.full_rebuild_boundary {
                    self.refresh_idle_frontier_publication_after_full_rebuild()?;
                }
                Ok(outcome)
            }
        }
    }

    pub(super) fn full_rebuild_pending(&self) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM semantic_maintenance_state WHERE key = ?1
                 )",
                [FULL_REBUILD_STATE],
                |row| row.get::<_, bool>(0),
            )
            .map_err(Into::into)
    }

    pub(super) fn reconcile_pending_full_rebuild(
        &mut self,
        frontier: &mut SourceProjectionFrontier,
        progress: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<Option<SourceBackedSemanticOutcome>> {
        if !self.full_rebuild_pending()? {
            return Ok(None);
        }
        self.flat
            .begin_reconciliation_view(FULL_REBUILD_STATE)
            .map_err(anyhow::Error::new)?;
        let event_ids = self
            .flat
            .reconciliation_event_ids(FULL_REBUILD_STATE, super::MAX_SOURCE_EVENT_PAGE_ITEMS)
            .map_err(anyhow::Error::new)?;
        if !event_ids.is_empty() {
            let deleted_chunks = self.delete_events_coordinated(&event_ids)?;
            let sequence = advance_frontier_progress(self, frontier)?;
            progress(sequence)?;
            return Ok(Some(SourceBackedSemanticOutcome {
                deleted_chunks,
                work_remaining: true,
                semantic_progress_sequence: Some(sequence),
                full_rebuild_boundary: true,
                ..SourceBackedSemanticOutcome::default()
            }));
        }
        self.flat
            .finish_reconciliation_view_coordinated()
            .map_err(anyhow::Error::new)?;
        frontier.flat_publication = self
            .flat
            .active_publication_token()
            .map_err(anyhow::Error::new)?;
        frontier.flat_staging = None;
        let transaction = self.conn.transaction()?;
        transaction.execute(
            "DELETE FROM semantic_maintenance_state WHERE key = ?1",
            [FULL_REBUILD_STATE],
        )?;
        super::commit_frontier_after_flat(&transaction, frontier, None, false)?;
        transaction.commit()?;
        Ok(Some(SourceBackedSemanticOutcome {
            work_remaining: true,
            full_rebuild_boundary: true,
            ..SourceBackedSemanticOutcome::default()
        }))
    }

    pub(super) fn refresh_idle_frontier_publication_after_full_rebuild(&self) -> Result<()> {
        let Some(mut frontier) = self.source_frontier()? else {
            return Ok(());
        };
        if frontier.active_source_identity_digest.is_some() {
            return Err(super::SemanticVectorStoreError::reset_required(
                "full rebuild completed with an active semantic source frontier",
            )
            .into());
        }
        frontier.flat_publication = self
            .flat
            .active_publication_token()
            .map_err(anyhow::Error::new)?;
        frontier.flat_staging = None;
        self.store_source_frontier(&frontier)
    }
}

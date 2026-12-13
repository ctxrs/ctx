use super::*;

impl CoreMaterializationSession<'_> {
    pub(crate) fn ingest_prepared_event_pages_for_test(
        &mut self,
        prepared_pages: Vec<PreparedCoreEventDeltaPage>,
    ) -> Result<(), SegmentMaterializerError> {
        if prepared_pages.is_empty() {
            return Err(SegmentMaterializerError::Bounds);
        }
        for prepared in &prepared_pages {
            validate_prepared_request(prepared)?;
        }
        self.prepare_prior_event_proofs(None)?;
        let mutations = prepared_pages.iter().try_fold(0_u64, |total, page| {
            total
                .checked_add(
                    u64::try_from(page.page().deltas.len())
                        .map_err(|_| SegmentMaterializerError::Bounds)?,
                )
                .ok_or(SegmentMaterializerError::Bounds)
        })?;
        super::super::staging::apply_event_pages(
            self.materializer,
            self.candidate
                .as_mut()
                .ok_or(SegmentMaterializerError::Conflict)?,
            self.direct_candidate
                .as_mut()
                .ok_or(SegmentMaterializerError::Conflict)?,
            &self.reconciliation_cursor,
            &self.preparer,
            &prepared_pages,
            crate::core_materialization::CORE_MATERIALIZER_REVISION,
        )?;
        self.event_delta_pages = self
            .event_delta_pages
            .checked_add(
                u32::try_from(prepared_pages.len())
                    .map_err(|_| SegmentMaterializerError::Bounds)?,
            )
            .ok_or(SegmentMaterializerError::Bounds)?;
        self.event_mutations = self
            .event_mutations
            .checked_add(mutations)
            .ok_or(SegmentMaterializerError::Bounds)?;
        Ok(())
    }
}

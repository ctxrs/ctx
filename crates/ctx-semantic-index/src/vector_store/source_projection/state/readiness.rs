use std::collections::BTreeMap;

use anyhow::Result;

use super::super::manifest::{
    semantic_policy_fingerprint, source_consumer_build_id, source_contract_fingerprint,
    validate_generation_id, AcknowledgedSourceProjection, SOURCE_CONTRACT_VERSION,
};
use super::super::SemanticVectorStore;
use crate::{
    vector_store::control::FULL_REBUILD_STATE,
    vector_store::flat_segments::PinnedFlatGeneration,
    vector_store_schema::{semantic_owned_sidecar_result, SemanticVectorStoreError},
};

pub enum SourceBackedGenerationPin {
    NotReady,
    ReadyEmpty,
    Ready(PinnedFlatGeneration),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceBackedGenerationReadiness {
    NotReady,
    ReadyEmpty,
    Ready {
        flat_generation: u64,
        flat_generation_hash: String,
        active_events: usize,
        active_chunks: usize,
        active_vector_bytes: u64,
    },
}

impl SemanticVectorStore {
    pub fn source_backed_generation_readiness_exact(
        &self,
        core_generation_id: &str,
        semantic_documents: u64,
    ) -> Result<SourceBackedGenerationReadiness> {
        self.validate_passive_snapshot_coordination()?;
        let readiness = semantic_owned_sidecar_result((|| {
            let Some(projection) = self.acknowledged_source_projection(
                core_generation_id,
                Some(semantic_documents),
                None,
                None,
                false,
            )?
            else {
                return Ok(SourceBackedGenerationReadiness::NotReady);
            };
            if projection.projected_documents == 0 {
                return Ok(SourceBackedGenerationReadiness::ReadyEmpty);
            }
            Ok(SourceBackedGenerationReadiness::Ready {
                flat_generation: projection.flat_generation,
                flat_generation_hash: projection.flat_generation_hash,
                active_events: projection.active_events,
                active_chunks: projection.active_chunks,
                active_vector_bytes: projection.active_vector_bytes,
            })
        })())?;
        self.validate_passive_snapshot_coordination()?;
        Ok(readiness)
    }

    pub fn source_backed_generation_pin_exact(
        &self,
        core_generation_id: &str,
        semantic_documents: u64,
    ) -> Result<SourceBackedGenerationPin> {
        self.validate_passive_snapshot_coordination()?;
        let pin = semantic_owned_sidecar_result((|| {
            let Some(projection) = self.acknowledged_source_projection(
                core_generation_id,
                Some(semantic_documents),
                None,
                None,
                true,
            )?
            else {
                return Ok(SourceBackedGenerationPin::NotReady);
            };
            if projection.projected_documents == 0 {
                return Ok(SourceBackedGenerationPin::ReadyEmpty);
            }
            projection
                .flat
                .map(SourceBackedGenerationPin::Ready)
                .ok_or_else(|| {
                    SemanticVectorStoreError::reset_required(
                        "nonempty acknowledged semantic generation has no flat pin",
                    )
                    .into()
                })
        })())?;
        self.validate_passive_snapshot_coordination()?;
        Ok(pin)
    }

    pub(in super::super) fn acknowledged_source_projection(
        &self,
        core_generation_id: &str,
        expected_semantic_documents: Option<u64>,
        expected_contract_fingerprint: Option<&str>,
        expected_semantic_policy_fingerprint: Option<&str>,
        require_pin: bool,
    ) -> Result<Option<AcknowledgedSourceProjection>> {
        validate_generation_id(core_generation_id)?;
        let full_rebuild_pending = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM semantic_maintenance_state WHERE key = ?1
             )",
            [FULL_REBUILD_STATE],
            |row| row.get::<_, bool>(0),
        )?;
        if full_rebuild_pending {
            return Ok(None);
        }
        let Some(acknowledgement) = self.source_acknowledgement()? else {
            return Ok(None);
        };
        if self.source_frontier()?.is_some() {
            return Ok(None);
        }
        let fingerprint = match expected_contract_fingerprint {
            Some(fingerprint) => fingerprint.to_owned(),
            None => source_contract_fingerprint(self.contract())?,
        };
        if acknowledgement.contract_version != SOURCE_CONTRACT_VERSION
            || acknowledgement.contract_fingerprint != fingerprint
            || acknowledgement.core_generation_id != core_generation_id
            || acknowledgement.semantic_policy_fingerprint
                != expected_semantic_policy_fingerprint
                    .map(str::to_owned)
                    .unwrap_or(semantic_policy_fingerprint(self.contract())?)
            || acknowledgement.consumer_build_id
                != source_consumer_build_id(&fingerprint, core_generation_id)
            || expected_semantic_documents
                .is_some_and(|expected| acknowledgement.semantic_documents != expected)
        {
            return Ok(None);
        }
        let snapshot = self
            .flat
            .source_projection_snapshot()
            .map_err(anyhow::Error::new)?;
        let (
            receipt_count,
            receipt_hash,
            semantic_documents,
            projected_documents,
            filtered_documents,
        ) = match snapshot.as_ref() {
            Some(snapshot) => {
                let Some(summary) = snapshot.receipts_summary.as_ref() else {
                    return Ok(None);
                };
                (
                    summary.receipt_count,
                    summary.receipts_hash.clone(),
                    summary.semantic_documents,
                    summary.projected_documents,
                    summary.filtered_documents,
                )
            }
            None => self.source_receipts_summary(&BTreeMap::new())?,
        };
        if acknowledgement.source_receipt_count != receipt_count
            || acknowledgement.source_receipts_hash != receipt_hash
            || acknowledgement.semantic_documents != semantic_documents
            || acknowledgement.projected_documents != projected_documents
            || acknowledgement.filtered_documents != filtered_documents
            || acknowledgement
                .projected_documents
                .checked_add(acknowledgement.filtered_documents)
                != Some(acknowledgement.semantic_documents)
        {
            return Ok(None);
        }
        let manifest_stats = snapshot
            .as_ref()
            .map(|snapshot| snapshot.stats.clone())
            .unwrap_or_default();
        let exact_publication = acknowledgement.flat_generation == manifest_stats.generation
            && acknowledgement.flat_generation_hash
                == manifest_stats
                    .generation_hash
                    .as_deref()
                    .unwrap_or_default();
        let lossless_compaction = manifest_stats.generation > acknowledgement.flat_generation
            && self.flat_authority_matches_acknowledgement(&acknowledgement)?;
        let manifest_matches = (exact_publication || lossless_compaction)
            && acknowledgement.flat_active_events == manifest_stats.active_events as u64
            && acknowledgement.flat_active_chunks == manifest_stats.active_chunks as u64
            && acknowledgement.flat_active_events == acknowledgement.projected_documents
            && (acknowledgement.projected_documents != 0
                || acknowledgement.flat_active_chunks == 0);
        if !manifest_matches {
            return Ok(None);
        }
        let flat = if require_pin && acknowledgement.projected_documents != 0 {
            let Some(snapshot) = snapshot.as_ref() else {
                return Ok(None);
            };
            let pinned = self
                .flat
                .pin_snapshot(snapshot)
                .map_err(anyhow::Error::new)?;
            if pinned.generation() != manifest_stats.generation
                || pinned.generation_hash()
                    != manifest_stats
                        .generation_hash
                        .as_deref()
                        .unwrap_or_default()
                || pinned.stats().active_events as u64 != acknowledgement.flat_active_events
                || pinned.stats().active_chunks as u64 != acknowledgement.flat_active_chunks
            {
                return Ok(None);
            }
            Some(pinned)
        } else {
            None
        };
        Ok(Some(AcknowledgedSourceProjection {
            flat,
            projected_documents: acknowledgement.projected_documents,
            flat_generation: manifest_stats.generation,
            flat_generation_hash: manifest_stats.generation_hash.clone().unwrap_or_default(),
            active_events: manifest_stats.active_events,
            active_chunks: manifest_stats.active_chunks,
            active_vector_bytes: manifest_stats.active_vector_bytes,
        }))
    }
}

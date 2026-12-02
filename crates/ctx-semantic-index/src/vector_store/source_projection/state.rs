use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use ctx_history_index::{SemanticGenerationPolicy, SourceCoreRecordAggregate, VerifiedIndex};
use ctx_semantic_model::SemanticModelContract;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::manifest::{
    semantic_policy_fingerprint, source_consumer_build_id, source_contract_fingerprint,
    trusted_legacy_source_contract_fingerprints, validate_generation_id,
    AcknowledgedSourceProjection, SourceProjectionAcknowledgement, SourceProjectionFrontier,
    SourceTraversalPhase, SOURCE_ACKNOWLEDGEMENT_STATE, SOURCE_CONTRACT_VERSION,
    SOURCE_FRONTIER_STATE,
};
use super::{
    SemanticVectorStore, SourceBackedSemanticGeneration, SourceBackedSemanticOutcome,
    SourceBackedSemanticSource,
};
use crate::{
    vector_store::control::FULL_REBUILD_STATE,
    vector_store::flat_segments::{
        FlatPublicationToken, FlatPublishOutcome, FlatSourceReceipt, FlatSourceState,
        PinnedFlatGeneration,
    },
    vector_store_schema::{semantic_owned_sidecar_result, SemanticVectorStoreError},
};

const SOURCE_RECONCILIATION_DOMAIN: &[u8] = b"ctx-semantic-source-reconciliation-v1\0";
const RECEIPT_SET_DOMAIN: &[u8] = b"ctx-semantic-source-receipt-set-v1\0";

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

pub(super) type SourceProjectionStates = BTreeMap<String, Option<FlatSourceReceipt>>;

pub(super) fn source_projection_states(states: Vec<FlatSourceState>) -> SourceProjectionStates {
    states
        .into_iter()
        .map(|state| (state.source_identity_digest, state.receipt))
        .collect()
}

pub(super) fn source_receipt_matches(
    receipt: &FlatSourceReceipt,
    source: &SourceBackedSemanticSource,
    contract_fingerprint: &str,
    policy_fingerprint: &str,
) -> bool {
    receipt.source_identity_digest == source.aggregate.source_identity_digest()
        && receipt.indexed_documents == source.aggregate.indexed_documents()
        && receipt.semantic_eligible_documents <= receipt.indexed_documents
        && receipt.core_record_accumulator == source.aggregate.core_record_accumulator()
        && receipt.contract_fingerprint == contract_fingerprint
        && receipt.semantic_policy_fingerprint == policy_fingerprint
        && receipt
            .owned_event_count
            .checked_add(receipt.filtered_event_count)
            == Some(receipt.semantic_eligible_documents)
}

pub(super) fn count_completed_sources(
    generation: &SourceBackedSemanticGeneration,
    states: &SourceProjectionStates,
) -> u64 {
    generation
        .sources
        .iter()
        .filter(|source| {
            states
                .get(source.aggregate.source_identity_digest())
                .and_then(Option::as_ref)
                .is_some_and(|receipt| {
                    source_receipt_matches(
                        receipt,
                        source,
                        &generation.contract_fingerprint,
                        &generation.semantic_policy_fingerprint,
                    )
                })
        })
        .count() as u64
}

pub(super) fn source_receipt_allows_vector_reuse(
    receipt: &FlatSourceReceipt,
    generation: &SourceBackedSemanticGeneration,
) -> bool {
    receipt.semantic_policy_fingerprint == generation.semantic_policy_fingerprint
        && (receipt.contract_fingerprint == generation.contract_fingerprint
            || generation
                .trusted_legacy_contract_fingerprints
                .iter()
                .any(|fingerprint| fingerprint == &receipt.contract_fingerprint))
}

impl SourceBackedSemanticGeneration {
    pub(super) fn from_verified_index_with_policy(
        index: &VerifiedIndex,
        semantic_policy: SemanticGenerationPolicy,
        model_contract: &SemanticModelContract,
    ) -> Result<Self> {
        let mut generation = Self::from_verified_index_with_authority(
            index,
            semantic_policy,
            model_contract.descriptor().to_owned(),
        )?;
        generation.trusted_legacy_contract_fingerprints =
            trusted_legacy_source_contract_fingerprints(
                model_contract,
                &generation.semantic_policy_fingerprint,
            )?;
        Ok(generation)
    }
}

impl SemanticVectorStore {
    pub fn source_backed_reconciliation_contract_matches_at(
        path: &Path,
        contract: &SemanticModelContract,
    ) -> Result<Option<bool>> {
        if !path.exists() {
            return Ok(None);
        }
        let store = match Self::open_read_only(path, contract) {
            Ok(Some(store)) => store,
            Ok(None) => return Ok(Some(false)),
            Err(error)
                if crate::vector_store_schema::semantic_vector_failure_kind(&error)
                    == Some(
                        crate::vector_store_schema::SemanticVectorFailureKind::ResetRequired,
                    ) =>
            {
                return Ok(Some(false));
            }
            Err(error) => return Err(error),
        };
        Ok(Some(store.source_backed_reconciliation_contract_matches()?))
    }

    pub fn open_source_backed_reconciliation_if_contract_matches_at(
        path: &Path,
        contract: &SemanticModelContract,
    ) -> Result<Option<Self>> {
        Self::open_writable_if_matching(path, contract, |store| {
            store.source_backed_reconciliation_contract_matches()
        })
    }

    #[cfg(test)]
    pub(crate) fn open_source_backed_reconciliation_if_contract_matches_after_match(
        path: &Path,
        contract: &SemanticModelContract,
        matched: impl FnOnce(),
    ) -> Result<Option<Self>> {
        Self::open_writable_if_matching_after_match(
            path,
            contract,
            |store| store.source_backed_reconciliation_contract_matches(),
            matched,
        )
    }

    fn source_backed_reconciliation_contract_matches(&self) -> Result<bool> {
        match self.flat.active_stats() {
            Ok(_) => {}
            Err(
                crate::vector_store::flat_segments::FlatStoreError::Corrupt(_)
                | crate::vector_store::flat_segments::FlatStoreError::Incompatible(_)
                | crate::vector_store::flat_segments::FlatStoreError::LegacySchema(_),
            ) => return Ok(false),
            Err(error) => return Err(anyhow::Error::new(error)),
        }
        let expected = source_contract_fingerprint(&self.contract)?;
        let frontier: Option<SourceProjectionFrontier> =
            maintenance_json_from_connection(&self.conn, SOURCE_FRONTIER_STATE)?;
        let acknowledgement: Option<SourceProjectionAcknowledgement> =
            maintenance_json_from_connection(&self.conn, SOURCE_ACKNOWLEDGEMENT_STATE)?;
        let persisted = frontier
            .map(|frontier| frontier.contract_fingerprint)
            .or_else(|| {
                acknowledgement.map(|acknowledgement| acknowledgement.contract_fingerprint)
            });
        Ok(persisted.as_deref() == Some(expected.as_str()))
    }

    pub(crate) fn record_flat_model_contract_reset(&self) -> Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO semantic_maintenance_state(key, value) VALUES (?1, 'true')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [FULL_REBUILD_STATE],
        )?;
        transaction.execute(
            "DELETE FROM semantic_maintenance_state WHERE key IN (?1, ?2)",
            [SOURCE_FRONTIER_STATE, SOURCE_ACKNOWLEDGEMENT_STATE],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub(super) fn source_frontier(&self) -> Result<Option<SourceProjectionFrontier>> {
        self.maintenance_json(SOURCE_FRONTIER_STATE)
    }

    pub(super) fn source_acknowledgement(&self) -> Result<Option<SourceProjectionAcknowledgement>> {
        self.maintenance_json(SOURCE_ACKNOWLEDGEMENT_STATE)
    }

    pub(super) fn recover_lost_flat_publication(&self) -> Result<()> {
        let current = self
            .flat
            .active_publication_token()
            .map_err(anyhow::Error::new)?;
        if let Some(mut frontier) = self.source_frontier()? {
            match publication_order(&frontier.flat_publication, &current)? {
                std::cmp::Ordering::Greater => {
                    restart_generation_frontier(&mut frontier, current);
                    let transaction = self.conn.unchecked_transaction()?;
                    store_frontier(&transaction, &frontier)?;
                    transaction.execute(
                        "DELETE FROM semantic_maintenance_state WHERE key = ?1",
                        [SOURCE_ACKNOWLEDGEMENT_STATE],
                    )?;
                    transaction.commit()?;
                }
                std::cmp::Ordering::Less => {
                    if self.full_rebuild_pending()?
                        && frontier.active_source_identity_digest.is_none()
                    {
                        // A full-rebuild deletion page commits Flat before its
                        // separate frontier/sequence receipt. That crash window
                        // must resume from the durable Flat publication without
                        // inventing a sequence for the interrupted page.
                        frontier.flat_publication = current;
                        frontier.flat_staging = None;
                        self.store_source_frontier(&frontier)?;
                        return Ok(());
                    }
                    let source = frontier
                        .active_source_identity_digest
                        .as_deref()
                        .ok_or_else(|| {
                            SemanticVectorStoreError::reset_required(
                                "active Flat publication is ahead of an idle semantic frontier",
                            )
                        })?;
                    if !self
                        .flat
                        .retained_source_candidate(source, &frontier.flat_publication, &current)
                        .map_err(anyhow::Error::new)?
                    {
                        return Err(SemanticVectorStoreError::reset_required(
                            "active Flat publication disagrees with retained source candidate",
                        )
                        .into());
                    }
                }
                std::cmp::Ordering::Equal => {
                    if frontier.active_source_identity_digest.is_none() {
                        self.flat
                            .acknowledge_source_staging(&current)
                            .map_err(anyhow::Error::new)?;
                    }
                }
            }
            return Ok(());
        }

        if let Some(acknowledgement) = self.source_acknowledgement()? {
            let acknowledged = FlatPublicationToken {
                generation: acknowledgement.flat_generation,
                generation_hash: (!acknowledgement.flat_generation_hash.is_empty())
                    .then_some(acknowledgement.flat_generation_hash.clone()),
            };
            match publication_order(&acknowledged, &current)? {
                std::cmp::Ordering::Greater => {
                    let frontier = frontier_from_acknowledgement(&acknowledgement, current);
                    let transaction = self.conn.unchecked_transaction()?;
                    store_frontier(&transaction, &frontier)?;
                    transaction.execute(
                        "DELETE FROM semantic_maintenance_state WHERE key = ?1",
                        [SOURCE_ACKNOWLEDGEMENT_STATE],
                    )?;
                    transaction.commit()?;
                }
                std::cmp::Ordering::Less => {
                    if !self.flat_authority_matches_acknowledgement(&acknowledgement)? {
                        return Err(SemanticVectorStoreError::reset_required(
                            "active Flat publication is ahead of its final acknowledgement",
                        )
                        .into());
                    }
                }
                std::cmp::Ordering::Equal => {}
            }
        }
        Ok(())
    }

    pub(super) fn maintenance_json<T>(&self, key: &str) -> Result<Option<T>>
    where
        T: for<'de> Deserialize<'de>,
    {
        maintenance_json_from_connection(&self.conn, key)
    }

    pub(super) fn store_source_frontier(&self, frontier: &SourceProjectionFrontier) -> Result<()> {
        self.conn.execute(
            "INSERT INTO semantic_maintenance_state(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SOURCE_FRONTIER_STATE, serde_json::to_string(frontier)?],
        )?;
        Ok(())
    }

    pub(super) fn source_receipts_summary(
        &self,
        states: &SourceProjectionStates,
    ) -> Result<(u64, String, u64, u64, u64)> {
        let mut digest = Sha256::new();
        digest.update(RECEIPT_SET_DOMAIN);
        let mut projected_documents = 0_u64;
        let mut semantic_documents = 0_u64;
        let mut filtered_documents = 0_u64;
        let mut receipt_count = 0_u64;
        for receipt in states.values() {
            let receipt = receipt.as_ref().ok_or_else(|| {
                SemanticVectorStoreError::reset_required(
                    "semantic Flat source state is incomplete at generation finalization",
                )
            })?;
            digest.update(serde_json::to_vec(receipt)?);
            digest.update([0]);
            receipt_count = receipt_count.checked_add(1).ok_or_else(|| {
                SemanticVectorStoreError::reset_required("semantic source receipt count overflowed")
            })?;
            projected_documents = projected_documents
                .checked_add(receipt.owned_event_count)
                .ok_or_else(|| {
                    SemanticVectorStoreError::reset_required(
                        "semantic source receipt count overflowed",
                    )
                })?;
            semantic_documents = semantic_documents
                .checked_add(receipt.semantic_eligible_documents)
                .ok_or_else(|| {
                    SemanticVectorStoreError::reset_required(
                        "semantic source candidate count overflowed",
                    )
                })?;
            filtered_documents = filtered_documents
                .checked_add(receipt.filtered_event_count)
                .ok_or_else(|| {
                    SemanticVectorStoreError::reset_required(
                        "semantic filtered receipt count overflowed",
                    )
                })?;
        }
        Ok((
            receipt_count,
            hex(&digest.finalize()),
            semantic_documents,
            projected_documents,
            filtered_documents,
        ))
    }

    fn flat_authority_matches_acknowledgement(
        &self,
        acknowledgement: &SourceProjectionAcknowledgement,
    ) -> Result<bool> {
        let states =
            source_projection_states(self.flat.source_states().map_err(anyhow::Error::new)?);
        if states.values().any(Option::is_none) {
            return Ok(false);
        }
        let (
            receipt_count,
            receipt_hash,
            semantic_documents,
            projected_documents,
            filtered_documents,
        ) = self.source_receipts_summary(&states)?;
        let stats = self.flat.active_stats().map_err(anyhow::Error::new)?;
        Ok(acknowledgement.source_receipt_count == receipt_count
            && acknowledgement.source_receipts_hash == receipt_hash
            && acknowledgement.semantic_documents == semantic_documents
            && acknowledgement.projected_documents == projected_documents
            && acknowledgement.filtered_documents == filtered_documents
            && acknowledgement
                .projected_documents
                .checked_add(acknowledgement.filtered_documents)
                == Some(acknowledgement.semantic_documents)
            && acknowledgement.flat_active_events == stats.active_events as u64
            && acknowledgement.flat_active_chunks == stats.active_chunks as u64
            && self
                .flat
                .source_receipts_match_active_authority()
                .map_err(anyhow::Error::new)?)
    }

    pub(super) fn finish_source_generation(
        &mut self,
        frontier: &SourceProjectionFrontier,
        generation: &SourceBackedSemanticGeneration,
        states: &SourceProjectionStates,
        checkpoint: &mut dyn FnMut() -> Result<()>,
        progress: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<SourceBackedSemanticOutcome> {
        let contract_fingerprint = &generation.contract_fingerprint;
        if states.len() != generation.sources.len()
            || generation.sources.iter().any(|source| {
                states
                    .get(source.aggregate.source_identity_digest())
                    .and_then(Option::as_ref)
                    .is_none_or(|receipt| {
                        !source_receipt_matches(
                            receipt,
                            source,
                            contract_fingerprint,
                            &generation.semantic_policy_fingerprint,
                        )
                    })
            })
        {
            return Err(SemanticVectorStoreError::reset_required(
                "semantic generation receipts do not match target Core source aggregates",
            )
            .into());
        }

        let (
            source_receipt_count,
            source_receipts_hash,
            semantic_documents,
            receipt_documents,
            filtered_documents,
        ) = self.source_receipts_summary(states)?;
        if receipt_documents.checked_add(filtered_documents) != Some(semantic_documents) {
            return Err(SemanticVectorStoreError::reset_required(
                "semantic source receipts do not account for every pre-filter Core candidate",
            )
            .into());
        }
        let stats = self.flat.active_stats().map_err(anyhow::Error::new)?;
        if stats.active_events as u64 != receipt_documents
            || (receipt_documents == 0 && stats.active_chunks != 0)
            || (receipt_documents != 0 && stats.active_chunks < stats.active_events)
        {
            return Err(SemanticVectorStoreError::reset_required(
                "semantic source receipts do not match flat manifest counters",
            )
            .into());
        }
        let acknowledgement = SourceProjectionAcknowledgement {
            contract_version: frontier.contract_version,
            contract_fingerprint: frontier.contract_fingerprint.clone(),
            core_generation_id: frontier.core_generation_id.clone(),
            semantic_policy_fingerprint: frontier.semantic_policy_fingerprint.clone(),
            consumer_build_id: frontier.consumer_build_id.clone(),
            semantic_documents,
            projected_documents: receipt_documents,
            filtered_documents,
            source_receipt_count,
            source_receipts_hash,
            flat_generation: stats.generation,
            flat_generation_hash: stats.generation_hash.unwrap_or_default(),
            flat_active_events: stats.active_events as u64,
            flat_active_chunks: stats.active_chunks as u64,
            semantic_progress_sequence: frontier
                .semantic_progress_sequence
                .checked_add(1)
                .ok_or_else(|| {
                    SemanticVectorStoreError::reset_required(
                        "semantic progress sequence overflowed",
                    )
                })?,
        };
        let transaction = self.conn.transaction()?;
        transaction.execute(
            "INSERT INTO semantic_maintenance_state(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                SOURCE_ACKNOWLEDGEMENT_STATE,
                serde_json::to_string(&acknowledgement)?
            ],
        )?;
        transaction.execute(
            "DELETE FROM semantic_maintenance_state WHERE key = ?1",
            [SOURCE_FRONTIER_STATE],
        )?;
        checkpoint()?;
        transaction.commit()?;
        #[cfg(test)]
        if self.flat.take_source_acknowledgement_failure() {
            return Err(anyhow::anyhow!(
                "injected failure after semantic source acknowledgement"
            ));
        }
        progress(acknowledgement.semantic_progress_sequence)?;
        Ok(SourceBackedSemanticOutcome {
            ready: true,
            semantic_progress_sequence: Some(acknowledgement.semantic_progress_sequence),
            ..SourceBackedSemanticOutcome::default()
        })
    }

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

    pub(super) fn acknowledged_source_projection(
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

    pub(super) fn begin_or_resume_source_generation(
        &self,
        generation: &SourceBackedSemanticGeneration,
    ) -> Result<SourceProjectionFrontier> {
        let fingerprint = generation.contract_fingerprint.clone();
        let previous_frontier = self.source_frontier()?;
        if let Some(frontier) = previous_frontier.as_ref() {
            if frontier.contract_version == SOURCE_CONTRACT_VERSION
                && frontier.contract_fingerprint == fingerprint
                && frontier.core_generation_id == generation.core_generation_id
                && frontier.semantic_policy_fingerprint == generation.semantic_policy_fingerprint
            {
                return Ok(frontier.clone());
            }
        }
        let current_flat = self
            .flat
            .active_publication_token()
            .map_err(anyhow::Error::new)?;
        let full_rebuild_pending = self.full_rebuild_pending()?;
        let carry_over = (!full_rebuild_pending)
            .then_some(previous_frontier.as_ref())
            .flatten()
            .filter(|previous| {
                previous.contract_version == SOURCE_CONTRACT_VERSION
                    && previous.contract_fingerprint == fingerprint
                    && previous.semantic_policy_fingerprint
                        == generation.semantic_policy_fingerprint
                    && !previous.removing_source
                    && previous.flat_publication == current_flat
                    && previous
                        .active_source_identity_digest
                        .as_deref()
                        .and_then(|digest| generation.source(digest))
                        .is_some_and(|source| {
                            let expected_id = source_reconciliation_id(
                                &fingerprint,
                                &generation.semantic_policy_fingerprint,
                                &source.aggregate,
                            );
                            previous.active_source_reconciliation_id.as_deref()
                                == Some(expected_id.as_str())
                                && previous.active_source_indexed_documents
                                    == source.aggregate.indexed_documents()
                        })
            });
        let frontier = if let Some(previous) = carry_over {
            // Preserve durable in-flight staging for an unchanged source across
            // a Core generation advance so interleaving Core refreshes never
            // throws away already-embedded pages or starves multi-page sources.
            SourceProjectionFrontier {
                contract_version: SOURCE_CONTRACT_VERSION,
                contract_fingerprint: fingerprint.clone(),
                core_generation_id: generation.core_generation_id.clone(),
                semantic_policy_fingerprint: generation.semantic_policy_fingerprint.clone(),
                consumer_build_id: source_consumer_build_id(
                    &fingerprint,
                    &generation.core_generation_id,
                ),
                source_traversal_phase: SourceTraversalPhase::RemovingStaleSources,
                source_traversal_after_identity_digest: None,
                active_source_identity_digest: previous.active_source_identity_digest.clone(),
                active_source_reconciliation_id: previous.active_source_reconciliation_id.clone(),
                active_source_indexed_documents: previous.active_source_indexed_documents,
                processed_source_documents: previous.processed_source_documents,
                processed_source_semantic_documents: previous.processed_source_semantic_documents,
                processed_source_filtered_documents: previous.processed_source_filtered_documents,
                after_identity: previous.after_identity.clone(),
                source_scan_complete: previous.source_scan_complete,
                removing_source: false,
                vector_reuse_allowed: previous.vector_reuse_allowed,
                last_failure: None,
                flat_publication: current_flat,
                flat_staging: previous.flat_staging.clone(),
                semantic_progress_sequence: 0,
            }
        } else {
            SourceProjectionFrontier {
                contract_version: SOURCE_CONTRACT_VERSION,
                contract_fingerprint: fingerprint.clone(),
                core_generation_id: generation.core_generation_id.clone(),
                semantic_policy_fingerprint: generation.semantic_policy_fingerprint.clone(),
                consumer_build_id: source_consumer_build_id(
                    &fingerprint,
                    &generation.core_generation_id,
                ),
                source_traversal_phase: SourceTraversalPhase::RemovingStaleSources,
                source_traversal_after_identity_digest: None,
                active_source_identity_digest: None,
                active_source_reconciliation_id: None,
                active_source_indexed_documents: 0,
                processed_source_documents: 0,
                processed_source_semantic_documents: 0,
                processed_source_filtered_documents: 0,
                after_identity: None,
                source_scan_complete: false,
                removing_source: false,
                vector_reuse_allowed: false,
                last_failure: None,
                flat_publication: current_flat,
                flat_staging: None,
                semantic_progress_sequence: 0,
            }
        };
        let transaction = self.conn.unchecked_transaction()?;
        store_frontier(&transaction, &frontier)?;
        transaction.execute(
            "DELETE FROM semantic_maintenance_state WHERE key = ?1",
            [SOURCE_ACKNOWLEDGEMENT_STATE],
        )?;
        transaction.commit()?;
        Ok(frontier)
    }

    pub(super) fn start_source_reconciliation(
        &self,
        frontier: &mut SourceProjectionFrontier,
        source: &SourceBackedSemanticSource,
        generation: &SourceBackedSemanticGeneration,
        vector_reuse_allowed: bool,
    ) -> Result<()> {
        let source_identity_digest = source.aggregate.source_identity_digest();
        frontier.active_source_identity_digest = Some(source_identity_digest.to_owned());
        frontier.active_source_reconciliation_id = Some(source_reconciliation_id(
            &frontier.contract_fingerprint,
            &generation.semantic_policy_fingerprint,
            &source.aggregate,
        ));
        frontier.active_source_indexed_documents = source.aggregate.indexed_documents();
        frontier.processed_source_documents = 0;
        frontier.processed_source_semantic_documents = 0;
        frontier.processed_source_filtered_documents = 0;
        frontier.after_identity = None;
        frontier.source_scan_complete = false;
        frontier.removing_source = false;
        frontier.vector_reuse_allowed = vector_reuse_allowed;
        frontier.flat_staging = None;
        frontier.last_failure = None;
        self.store_source_frontier(frontier)
    }

    pub(super) fn start_source_removal(
        &self,
        frontier: &mut SourceProjectionFrontier,
        source_identity_digest: &str,
    ) -> Result<()> {
        frontier.active_source_identity_digest = Some(source_identity_digest.to_owned());
        frontier.active_source_reconciliation_id = None;
        frontier.active_source_indexed_documents = 0;
        frontier.processed_source_documents = 0;
        frontier.processed_source_semantic_documents = 0;
        frontier.processed_source_filtered_documents = 0;
        frontier.after_identity = None;
        frontier.source_scan_complete = true;
        frontier.removing_source = true;
        frontier.vector_reuse_allowed = false;
        frontier.flat_staging = None;
        frontier.last_failure = None;
        self.store_source_frontier(frontier)
    }
}

pub(super) fn commit_frontier_after_flat(
    transaction: &Transaction<'_>,
    frontier: &mut SourceProjectionFrontier,
    publication: Option<&FlatPublishOutcome>,
    advance_semantic_progress: bool,
) -> Result<Option<u64>> {
    if let Some(publication) = publication {
        frontier.flat_publication = publication.token();
        frontier.flat_staging = None;
    }
    let sequence = if advance_semantic_progress {
        frontier.semantic_progress_sequence = frontier
            .semantic_progress_sequence
            .checked_add(1)
            .ok_or_else(|| {
                SemanticVectorStoreError::reset_required("semantic progress sequence overflowed")
            })?;
        Some(frontier.semantic_progress_sequence)
    } else {
        None
    };
    store_frontier(transaction, frontier)?;
    Ok(sequence)
}

/// Records progress after a Flat operation whose own coordinated commit has
/// already completed. A crash before this second durable write is conservative:
/// completed work may be replayed, but never reported as having advanced.
pub(super) fn advance_frontier_progress(
    store: &SemanticVectorStore,
    frontier: &mut SourceProjectionFrontier,
) -> Result<u64> {
    // Full-rebuild deletion pages publish a new Flat generation outside the
    // source-page helper. Bind the frontier to that committed publication
    // before recording its sequence so restart recovery observes one coherent
    // durable boundary.
    frontier.flat_publication = store
        .flat
        .active_publication_token()
        .map_err(anyhow::Error::new)?;
    frontier.flat_staging = None;
    frontier.semantic_progress_sequence = frontier
        .semantic_progress_sequence
        .checked_add(1)
        .ok_or_else(|| {
            SemanticVectorStoreError::reset_required("semantic progress sequence overflowed")
        })?;
    store.store_source_frontier(frontier)?;
    Ok(frontier.semantic_progress_sequence)
}

fn publication_order(
    expected: &FlatPublicationToken,
    current: &FlatPublicationToken,
) -> Result<std::cmp::Ordering> {
    match expected.generation.cmp(&current.generation) {
        std::cmp::Ordering::Equal if current.generation_hash != expected.generation_hash => {
            Err(SemanticVectorStoreError::reset_required(
                "semantic Flat publication generation has a different manifest hash",
            )
            .into())
        }
        ordering => Ok(ordering),
    }
}

fn restart_generation_frontier(
    frontier: &mut SourceProjectionFrontier,
    current: FlatPublicationToken,
) {
    frontier.source_traversal_phase = SourceTraversalPhase::RemovingStaleSources;
    frontier.source_traversal_after_identity_digest = None;
    clear_active_source(frontier);
    frontier.flat_publication = current;
}

fn frontier_from_acknowledgement(
    acknowledgement: &SourceProjectionAcknowledgement,
    current: FlatPublicationToken,
) -> SourceProjectionFrontier {
    SourceProjectionFrontier {
        contract_version: acknowledgement.contract_version,
        contract_fingerprint: acknowledgement.contract_fingerprint.clone(),
        core_generation_id: acknowledgement.core_generation_id.clone(),
        semantic_policy_fingerprint: acknowledgement.semantic_policy_fingerprint.clone(),
        consumer_build_id: acknowledgement.consumer_build_id.clone(),
        source_traversal_phase: SourceTraversalPhase::RemovingStaleSources,
        source_traversal_after_identity_digest: None,
        active_source_identity_digest: None,
        active_source_reconciliation_id: None,
        active_source_indexed_documents: 0,
        processed_source_documents: 0,
        processed_source_semantic_documents: 0,
        processed_source_filtered_documents: 0,
        after_identity: None,
        source_scan_complete: false,
        removing_source: false,
        vector_reuse_allowed: false,
        last_failure: None,
        flat_publication: current,
        flat_staging: None,
        semantic_progress_sequence: acknowledgement.semantic_progress_sequence,
    }
}

fn maintenance_json_from_connection<T>(conn: &Connection, key: &str) -> Result<Option<T>>
where
    T: for<'de> Deserialize<'de>,
{
    let value = conn
        .query_row(
            "SELECT value FROM semantic_maintenance_state WHERE key = ?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    value
        .map(|value| {
            serde_json::from_str(&value).map_err(|error| {
                SemanticVectorStoreError::reset_required(format!(
                    "semantic vector store has invalid {key} state: {error}"
                ))
                .into()
            })
        })
        .transpose()
}

pub(super) fn store_frontier(
    transaction: &Transaction<'_>,
    frontier: &SourceProjectionFrontier,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO semantic_maintenance_state(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![SOURCE_FRONTIER_STATE, serde_json::to_string(frontier)?],
    )?;
    Ok(())
}

pub(super) fn clear_active_source(frontier: &mut SourceProjectionFrontier) {
    frontier.active_source_identity_digest = None;
    frontier.active_source_reconciliation_id = None;
    frontier.active_source_indexed_documents = 0;
    frontier.processed_source_documents = 0;
    frontier.processed_source_semantic_documents = 0;
    frontier.processed_source_filtered_documents = 0;
    frontier.after_identity = None;
    frontier.source_scan_complete = false;
    frontier.removing_source = false;
    frontier.vector_reuse_allowed = false;
    frontier.flat_staging = None;
    frontier.last_failure = None;
}

pub(super) fn source_reconciliation_id(
    contract_fingerprint: &str,
    semantic_policy_fingerprint: &str,
    aggregate: &SourceCoreRecordAggregate,
) -> String {
    let mut digest = Sha256::new();
    digest.update(SOURCE_RECONCILIATION_DOMAIN);
    digest.update(contract_fingerprint.as_bytes());
    digest.update(semantic_policy_fingerprint.as_bytes());
    digest.update(aggregate.source_identity_digest().as_bytes());
    digest.update(aggregate.indexed_documents().to_be_bytes());
    digest.update(aggregate.core_record_accumulator().as_bytes());
    hex(&digest.finalize())
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

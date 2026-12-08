use std::collections::{HashMap, HashSet};

use ctx_history_index_format::SessionAuthorityKey;

use super::*;

mod segment;
use segment::{
    aggregate_segment_for_archive_plan, collect_matched_session_counts,
    collect_workspace_first_seen, validate_archive_plan_fast_fields, DocAnchor, PageSessionState,
    WorkspaceFirstSeen, SPARSE_SESSION_THRESHOLD,
};

pub(super) const MAX_WORKSPACE_VALUES: usize = 8;

/// Whole-conversation and aggregate scope counts derived from indexed fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArchiveSelectionScopeCounts {
    pub matched_records: u64,
    pub retained_records: u64,
    pub records_before_window: u64,
    pub records_after_window: u64,
    pub untimed_records: u64,
    pub records_without_workspace: u64,
    pub records_outside_workspace: u64,
    pub records_with_other_workspaces: u64,
}

/// One selected conversation identity with its matched event count and native
/// JSONL byte total.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSelectedSession {
    pub session_id: StableEntityId,
    pub source_digest: [u8; 32],
    pub session_digest_hex: String,
    pub source_digest_hex: String,
    pub matched_records: u64,
    pub native_member_bytes: u64,
}

/// One hydrated conversation in the requested `(after, limit]` preview page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivePreviewConversation {
    pub session_id: StableEntityId,
    pub session_digest_hex: String,
    pub source_digest_hex: String,
    pub native_member_bytes: u64,
    pub provider: String,
    pub provider_session_id: Option<String>,
    pub first_occurred_at_unix_ms: Option<i64>,
    pub last_occurred_at_unix_ms: Option<i64>,
    pub scope: ArchiveSelectionScopeCounts,
    pub workspace_values: Vec<(String, bool)>,
    pub workspace_values_truncated: bool,
}

/// Complete generation-pinned selection summary plus the requested preview page.
#[derive(Debug, Clone)]
pub struct ArchiveSelectionPlan {
    pub selected_sessions: Vec<ArchiveSelectedSession>,
    pub aggregate_scope: ArchiveSelectionScopeCounts,
    pub conversations: Vec<ArchivePreviewConversation>,
    pub conversations_truncated: bool,
    pub next_after: Option<String>,
}

impl VerifiedIndex {
    /// Plans an archive selection on this pinned generation using fast fields
    /// and inverted indexes for corpus-wide selection and aggregates, decoding
    /// stored Core records only for the at-most `limit` conversations in the
    /// requested `(after, limit]` page.
    pub fn plan_archive_selection_with_control<F, C, E>(
        &self,
        selection: &CoreEventRangeSelection,
        limit: usize,
        after: Option<&str>,
        mut admits_session: F,
        mut control: C,
    ) -> std::result::Result<ArchiveSelectionPlan, E>
    where
        F: FnMut(StableEntityId, [u8; 32]) -> bool,
        C: FnMut() -> std::result::Result<(), E>,
        E: From<CoreEventRangeError> + From<IndexError>,
    {
        control()?;
        let source_token = self.event_range_source_token(selection)?;
        if selection.filters().source_identity.is_some() && source_token.is_none() {
            return Ok(empty_archive_plan());
        }
        let fields = fields_from_schema(self.searcher.schema())?;
        validate_archive_plan_fast_fields(&self.searcher)?;

        let workspace_needle = selection
            .filters()
            .workspace
            .as_deref()
            .map(AsciiFoldSubstring::new)
            .transpose()?;
        let file_needle = selection
            .filters()
            .file
            .as_deref()
            .map(AsciiFoldSubstring::new)
            .transpose()?;

        // Step 1: resolve every live session identity from the sparse
        // `session_authority` inverted index (zero stored Core decodes).
        let all_authority = self.collect_live_session_authorities(fields, &mut control)?;
        let total_live_sessions = all_authority.len();
        let admitted: HashMap<Uuid, (StableEntityId, [u8; 32])> = all_authority
            .into_iter()
            .filter(|&(_, (session_id, source_digest))| admits_session(session_id, source_digest))
            .collect();
        if admitted.is_empty() {
            control()?;
            return Ok(empty_archive_plan());
        }

        // Step 2: compute matched record counts per admitted session without
        // decoding stored Core records.
        let unfiltered = selection.domain() == CoreEventRangeDomain::All
            && !selection.has_fully_indexed_filter();
        let mut selected: Vec<ArchiveSelectedSession> = if unfiltered {
            admitted
                .values()
                .map(|&(session_id, source_digest)| ArchiveSelectedSession {
                    session_id,
                    source_digest,
                    session_digest_hex: hex(&session_id.digest()),
                    source_digest_hex: hex(&source_digest),
                    matched_records: 0,
                    native_member_bytes: 0,
                })
                .collect()
        } else {
            let matched = collect_matched_session_counts(
                &self.searcher,
                selection,
                fields,
                source_token.as_deref(),
                &admitted,
                workspace_needle.as_ref(),
                file_needle.as_ref(),
                &mut control,
            )?;
            if matched.is_empty() {
                control()?;
                return Ok(empty_archive_plan());
            }
            matched
                .into_iter()
                .filter_map(|(uuid, matched_records)| {
                    if matched_records == 0 {
                        return None;
                    }
                    let &(session_id, source_digest) = admitted.get(&uuid)?;
                    Some(ArchiveSelectedSession {
                        session_id,
                        source_digest,
                        session_digest_hex: hex(&session_id.digest()),
                        source_digest_hex: hex(&source_digest),
                        matched_records,
                        native_member_bytes: 0,
                    })
                })
                .collect()
        };

        if selected.is_empty() {
            control()?;
            return Ok(empty_archive_plan());
        }

        // Step 3: deterministic ordering and page slice before per-event work.
        selected
            .sort_unstable_by(|left, right| left.session_digest_hex.cmp(&right.session_digest_hex));
        let start = after
            .map(|cursor| {
                selected.partition_point(|entry| entry.session_digest_hex.as_str() <= cursor)
            })
            .unwrap_or(0);
        let end = start.saturating_add(limit).min(selected.len());
        let conversations_truncated = end < selected.len();
        let next_after =
            conversations_truncated.then(|| selected[end - 1].session_digest_hex.clone());

        let uuid_to_sel: HashMap<Uuid, usize> = selected
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.session_id.as_uuid(), index))
            .collect();
        let mut page_states: Vec<PageSessionState> = (start..end)
            .map(|index| {
                let mut state = PageSessionState::default();
                state.scope.matched_records = selected[index].matched_records;
                state
            })
            .collect();

        let mut aggregate_scope = ArchiveSelectionScopeCounts::default();
        if !unfiltered {
            for entry in &selected {
                aggregate_scope.matched_records = aggregate_scope
                    .matched_records
                    .checked_add(entry.matched_records)
                    .ok_or(IndexError::CountOverflow)?;
            }
        }

        // Step 4: whole-conversation fast-field and workspace inverted-index
        // pass (zero stored Core decodes).
        let use_sparse_session_postings = selected.len() <= SPARSE_SESSION_THRESHOLD
            && selected.len().saturating_mul(4) < total_live_sessions.max(1);
        let since_unix_ms = selection.since_unix_ms();
        let until_unix_ms = selection.until_unix_ms();

        for (segment_ord_usize, segment) in self.searcher.segment_readers().iter().enumerate() {
            control()?;
            let segment_ord = SegmentOrdinal::try_from(segment_ord_usize)
                .map_err(|_| IndexError::CountOverflow)?;
            aggregate_segment_for_archive_plan(
                segment_ord,
                segment,
                fields,
                use_sparse_session_postings,
                unfiltered,
                start,
                end,
                since_unix_ms,
                until_unix_ms,
                workspace_needle.as_ref(),
                &uuid_to_sel,
                &mut selected,
                &mut aggregate_scope,
                &mut page_states,
                &mut control,
            )?;
        }

        if start < end {
            collect_workspace_first_seen(
                &self.searcher,
                fields,
                start,
                end,
                &uuid_to_sel,
                &mut page_states,
                workspace_needle.as_ref(),
                &mut control,
            )?;
        }

        if selected.iter().any(|entry| entry.native_member_bytes == 0) {
            return Err(IndexError::InvalidStoredDocumentField("session_id").into());
        }

        // Step 5: hydrate only the at-most `limit` page conversations (1 stored
        // Core decode per page session, plus tie-break only if one event adds
        // multiple distinct workspace values simultaneously).
        let mut conversations = Vec::with_capacity(page_states.len());
        for (page_pos, state) in page_states.into_iter().enumerate() {
            control()?;
            let entry = &selected[start + page_pos];
            let first_anchor = state
                .first_event
                .ok_or(IndexError::InvalidStoredDocumentField("session_id"))?;
            let first_record =
                stored_core_event_record(&self.searcher, first_anchor.address, fields)?;
            if first_record.session_id != entry.session_id
                || first_record.source.identity().digest() != entry.source_digest
            {
                return Err(IndexError::InvalidStoredDocumentField("session_id").into());
            }
            let (workspace_values, workspace_values_truncated) = self.finalize_workspace_values(
                selection,
                fields,
                first_anchor.address,
                &first_record.core_record,
                state.workspace_first_seen,
            )?;
            conversations.push(ArchivePreviewConversation {
                session_id: entry.session_id,
                session_digest_hex: entry.session_digest_hex.clone(),
                source_digest_hex: entry.source_digest_hex.clone(),
                native_member_bytes: entry.native_member_bytes,
                provider: first_record.event.provider,
                provider_session_id: first_record.event.provider_session_id,
                first_occurred_at_unix_ms: state.first_occurred_at_unix_ms,
                last_occurred_at_unix_ms: state.last_occurred_at_unix_ms,
                scope: state.scope,
                workspace_values,
                workspace_values_truncated,
            });
        }

        Ok(ArchiveSelectionPlan {
            selected_sessions: selected,
            aggregate_scope,
            conversations,
            conversations_truncated,
            next_after,
        })
    }

    fn collect_live_session_authorities<C, E>(
        &self,
        fields: Fields,
        control: &mut C,
    ) -> std::result::Result<HashMap<Uuid, (StableEntityId, [u8; 32])>, E>
    where
        C: FnMut() -> std::result::Result<(), E>,
        E: From<IndexError>,
    {
        let mut authorities: HashMap<Uuid, (StableEntityId, [u8; 32])> = HashMap::new();
        for segment in self.searcher.segment_readers() {
            control()?;
            let inverted = segment
                .inverted_index(fields.session_authority)
                .map_err(IndexError::from)?;
            let mut terms = inverted.terms().stream().map_err(IndexError::from)?;
            let mut steps = 0_u64;
            while terms.advance() {
                if steps & 0xfff == 0 {
                    control()?;
                }
                steps = steps.wrapping_add(1);
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)
                    .map_err(IndexError::from)?;
                let mut has_live = false;
                let mut doc = postings.doc();
                while doc != TERMINATED {
                    if steps & 0xfff == 0 {
                        control()?;
                    }
                    steps = steps.wrapping_add(1);
                    if !segment.is_deleted(doc) {
                        has_live = true;
                        break;
                    }
                    doc = postings.advance();
                }
                if !has_live {
                    continue;
                }
                let key = SessionAuthorityKey::decode(terms.key())?;
                let (session_id, source_owner) = key.identities()?;
                let uuid = session_id.as_uuid();
                let source_digest = source_owner.digest();
                if let Some(&(existing_session, existing_source)) = authorities.get(&uuid) {
                    if existing_session != session_id || existing_source != source_digest {
                        return Err(
                            IndexError::InvalidStoredDocumentField("session_authority").into()
                        );
                    }
                } else {
                    authorities.insert(uuid, (session_id, source_digest));
                }
            }
        }
        Ok(authorities)
    }

    fn finalize_workspace_values(
        &self,
        selection: &CoreEventRangeSelection,
        fields: Fields,
        first_address: DocAddress,
        first_core_record: &CoreRecord,
        first_seen: WorkspaceFirstSeen,
    ) -> Result<(Vec<(String, bool)>, bool)> {
        let total_distinct = first_seen.total_distinct;
        if total_distinct == 0 {
            return Ok((Vec::new(), false));
        }
        let mut ordered = first_seen.entries;
        ordered.sort_by(|left, right| {
            (
                left.2.event_sequence,
                left.2.occurred_at_unix_ms,
                left.2.event_id,
                left.0.as_str(),
            )
                .cmp(&(
                    right.2.event_sequence,
                    right.2.occurred_at_unix_ms,
                    right.2.event_id,
                    right.0.as_str(),
                ))
        });

        let mut values = Vec::with_capacity(total_distinct.min(MAX_WORKSPACE_VALUES));
        let append_group = |group_addr: DocAddress,
                            group: &[(String, bool, DocAnchor)],
                            values: &mut Vec<(String, bool)>|
         -> Result<()> {
            if group.is_empty() || values.len() == MAX_WORKSPACE_VALUES {
                return Ok(());
            }
            if group.len() == 1 {
                values.push((group[0].0.clone(), group[0].1));
                return Ok(());
            }
            let mut remaining: HashSet<&str> =
                group.iter().map(|(value, _, _)| value.as_str()).collect();
            let owned_record;
            let core_record = if group_addr == first_address {
                first_core_record
            } else {
                owned_record = stored_core_event_record(&self.searcher, group_addr, fields)?;
                &owned_record.core_record
            };
            for (value, matches) in selection.workspace_metadata(core_record) {
                if remaining.remove(value) {
                    values.push((value.to_owned(), matches));
                    if values.len() == MAX_WORKSPACE_VALUES {
                        break;
                    }
                }
            }
            if !remaining.is_empty() && values.len() < MAX_WORKSPACE_VALUES {
                for (value, matches, _) in group {
                    if remaining.remove(value.as_str()) {
                        values.push((value.clone(), *matches));
                        if values.len() == MAX_WORKSPACE_VALUES {
                            break;
                        }
                    }
                }
            }
            Ok(())
        };
        let mut idx = 0;
        while idx < ordered.len() && values.len() < MAX_WORKSPACE_VALUES {
            let group_addr = ordered[idx].2.address;
            let mut end = idx + 1;
            while end < ordered.len() && ordered[end].2.address == group_addr {
                end += 1;
            }
            append_group(group_addr, &ordered[idx..end], &mut values)?;
            idx = end;
        }
        if let Some(tie_anchor) = first_seen.tie_anchor {
            if values.len() < MAX_WORKSPACE_VALUES {
                let owned_record;
                let core_record = if tie_anchor.address == first_address {
                    first_core_record
                } else {
                    owned_record =
                        stored_core_event_record(&self.searcher, tie_anchor.address, fields)?;
                    &owned_record.core_record
                };
                let mut existing: HashSet<&str> =
                    ordered.iter().map(|entry| entry.0.as_str()).collect();
                for (value, matches) in selection.workspace_metadata(core_record) {
                    if existing.insert(value) {
                        values.push((value.to_owned(), matches));
                        if values.len() == MAX_WORKSPACE_VALUES {
                            break;
                        }
                    }
                }
            }
        }
        Ok((values, total_distinct > MAX_WORKSPACE_VALUES))
    }
}

fn empty_archive_plan() -> ArchiveSelectionPlan {
    ArchiveSelectionPlan {
        selected_sessions: Vec::new(),
        aggregate_scope: ArchiveSelectionScopeCounts::default(),
        conversations: Vec::new(),
        conversations_truncated: false,
        next_after: None,
    }
}

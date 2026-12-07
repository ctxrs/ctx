use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use ctx_history_index_format::SessionAuthorityKey;

use super::*;

const MAX_WORKSPACE_VALUES: usize = 8;
const SPARSE_SESSION_THRESHOLD: usize = 256;
const WS_KNOWN: u8 = 0b001;
const WS_MATCHED: u8 = 0b010;
const WS_OTHER: u8 = 0b100;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DocAnchor {
    event_sequence: u64,
    occurred_at_unix_ms: Option<i64>,
    event_id: Uuid,
    address: DocAddress,
}

impl DocAnchor {
    fn is_earlier_than(self, other: Self) -> bool {
        (self.event_sequence, self.occurred_at_unix_ms, self.event_id)
            < (
                other.event_sequence,
                other.occurred_at_unix_ms,
                other.event_id,
            )
    }
}

#[derive(Default)]
struct PageSessionState {
    first_event: Option<DocAnchor>,
    first_occurred_at_unix_ms: Option<i64>,
    last_occurred_at_unix_ms: Option<i64>,
    scope: ArchiveSelectionScopeCounts,
    workspace_first_seen: HashMap<String, (bool, DocAnchor)>,
}

type SegmentBitsets = Arc<Vec<Option<Arc<Vec<u64>>>>>;

struct MatchedSessionCountsCollector {
    admitted: Arc<HashSet<Uuid>>,
    workspace_bitsets: Option<SegmentBitsets>,
    file_bitsets: Option<SegmentBitsets>,
}

struct MatchedSessionCountsSegmentCollector {
    admitted: Arc<HashSet<Uuid>>,
    workspace_bits: Option<Arc<Vec<u64>>>,
    file_bits: Option<Arc<Vec<u64>>>,
    skip_segment: bool,
    high: tantivy::columnar::Column<u64>,
    low: tantivy::columnar::Column<u64>,
    counts: HashMap<Uuid, u64>,
    invalid: bool,
}

struct MatchedSessionCountsFruit {
    counts: HashMap<Uuid, u64>,
    invalid: bool,
}

impl Collector for MatchedSessionCountsCollector {
    type Fruit = Result<HashMap<Uuid, u64>>;
    type Child = MatchedSessionCountsSegmentCollector;

    fn for_segment(
        &self,
        segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let idx = segment_local_id as usize;
        let (workspace_bits, ws_empty) = match self.workspace_bitsets.as_ref() {
            Some(bitsets) => match bitsets.get(idx).and_then(Option::as_ref) {
                Some(bits) => (Some(Arc::clone(bits)), false),
                None => (None, true),
            },
            None => (None, false),
        };
        let (file_bits, file_empty) = match self.file_bitsets.as_ref() {
            Some(bitsets) => match bitsets.get(idx).and_then(Option::as_ref) {
                Some(bits) => (Some(Arc::clone(bits)), false),
                None => (None, true),
            },
            None => (None, false),
        };
        let fast = segment.fast_fields();
        Ok(MatchedSessionCountsSegmentCollector {
            admitted: Arc::clone(&self.admitted),
            workspace_bits,
            file_bits,
            skip_segment: ws_empty || file_empty,
            high: fast.u64(SESSION_ID_HIGH_FIELD)?,
            low: fast.u64(SESSION_ID_LOW_FIELD)?,
            counts: HashMap::new(),
            invalid: false,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<MatchedSessionCountsFruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut merged: HashMap<Uuid, u64> = HashMap::new();
        for fruit in segment_fruits {
            if fruit.invalid {
                return Ok(Err(IndexError::InvalidStoredDocumentField(
                    SESSION_ID_HIGH_FIELD,
                )));
            }
            for (session_id, count) in fruit.counts {
                let entry = merged.entry(session_id).or_insert(0);
                match entry.checked_add(count) {
                    Some(next) => *entry = next,
                    None => return Ok(Err(IndexError::CountOverflow)),
                }
            }
        }
        Ok(Ok(merged))
    }
}

impl SegmentCollector for MatchedSessionCountsSegmentCollector {
    type Fruit = MatchedSessionCountsFruit;

    fn collect(&mut self, doc: DocId, _score: Score) {
        if self.skip_segment || self.invalid {
            return;
        }
        if let Some(bits) = self.workspace_bits.as_deref() {
            if !doc_bit_is_set(bits, doc) {
                return;
            }
        }
        if let Some(bits) = self.file_bits.as_deref() {
            if !doc_bit_is_set(bits, doc) {
                return;
            }
        }
        let (Some(high), Some(low)) = (self.high.first(doc), self.low.first(doc)) else {
            self.invalid = true;
            return;
        };
        let session_id = Uuid::from_u128((u128::from(high) << 64) | u128::from(low));
        if self.admitted.contains(&session_id) {
            let entry = self.counts.entry(session_id).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    fn harvest(self) -> Self::Fruit {
        MatchedSessionCountsFruit {
            counts: self.counts,
            invalid: self.invalid,
        }
    }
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
            let matched = self.collect_matched_session_counts(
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
            while terms.advance() {
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)
                    .map_err(IndexError::from)?;
                let mut has_live = false;
                let mut doc = postings.doc();
                while doc != TERMINATED {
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

    #[allow(clippy::too_many_arguments)]
    fn collect_matched_session_counts<C, E>(
        &self,
        selection: &CoreEventRangeSelection,
        fields: Fields,
        source_token: Option<&str>,
        admitted: &HashMap<Uuid, (StableEntityId, [u8; 32])>,
        workspace_needle: Option<&AsciiFoldSubstring>,
        file_needle: Option<&AsciiFoldSubstring>,
        control: &mut C,
    ) -> std::result::Result<HashMap<Uuid, u64>, E>
    where
        C: FnMut() -> std::result::Result<(), E>,
        E: From<CoreEventRangeError> + From<IndexError>,
    {
        let workspace_bitsets = match workspace_needle {
            Some(needle) => Some(Arc::new(self.build_substring_bitsets(
                &workspace_fact_fields(fields),
                needle,
                control,
            )?)),
            None => None,
        };
        let file_bitsets = match file_needle {
            Some(needle) => Some(Arc::new(self.build_substring_bitsets(
                &[fields.fact_file],
                needle,
                control,
            )?)),
            None => None,
        };
        control()?;
        let base_query = event_range_exact_filter_query(selection, fields, source_token)?;
        let query: Box<dyn Query> = if admitted.len() <= SPARSE_SESSION_THRESHOLD {
            let session_filter = TermSetQuery::new(
                admitted
                    .keys()
                    .map(|uuid| Term::from_field_text(fields.session_id, &uuid.to_string()))
                    .collect::<Vec<_>>(),
            );
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, base_query),
                (Occur::Must, Box::new(session_filter)),
            ]))
        } else {
            base_query
        };
        let collector = MatchedSessionCountsCollector {
            admitted: Arc::new(admitted.keys().copied().collect()),
            workspace_bitsets,
            file_bitsets,
        };
        let counts = self
            .searcher
            .search(query.as_ref(), &collector)
            .map_err(IndexError::from)??;
        Ok(counts)
    }

    fn build_substring_bitsets<C, E>(
        &self,
        target_fields: &[Field],
        needle: &AsciiFoldSubstring,
        control: &mut C,
    ) -> std::result::Result<Vec<Option<Arc<Vec<u64>>>>, E>
    where
        C: FnMut() -> std::result::Result<(), E>,
        E: From<IndexError>,
    {
        let mut bitsets = Vec::with_capacity(self.searcher.segment_readers().len());
        for segment in self.searcher.segment_readers() {
            control()?;
            let word_count = usize::try_from(segment.max_doc())
                .map_err(|_| IndexError::CountOverflow)?
                .div_ceil(u64::BITS as usize);
            let mut bits = vec![0_u64; word_count];
            let mut any = false;
            for &field in target_fields {
                let inverted = segment.inverted_index(field).map_err(IndexError::from)?;
                let mut terms = inverted.terms().stream().map_err(IndexError::from)?;
                while terms.advance() {
                    let key = terms.key();
                    std::str::from_utf8(key)
                        .map_err(|_| IndexError::InvalidStoredDocumentField("literal_fact"))?;
                    if !needle.matches(key) {
                        continue;
                    }
                    let mut postings = inverted
                        .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)
                        .map_err(IndexError::from)?;
                    let mut doc = postings.doc();
                    while doc != TERMINATED {
                        if !segment.is_deleted(doc) {
                            let idx = doc as usize;
                            bits[idx / 64] |= 1_u64 << (idx % 64);
                            any = true;
                        }
                        doc = postings.advance();
                    }
                }
            }
            bitsets.push(any.then(|| Arc::new(bits)));
        }
        Ok(bitsets)
    }

    fn finalize_workspace_values(
        &self,
        selection: &CoreEventRangeSelection,
        fields: Fields,
        first_address: DocAddress,
        first_core_record: &CoreRecord,
        first_seen: HashMap<String, (bool, DocAnchor)>,
    ) -> Result<(Vec<(String, bool)>, bool)> {
        let total_distinct = first_seen.len();
        if total_distinct == 0 {
            return Ok((Vec::new(), false));
        }
        let mut ordered: Vec<(String, bool, DocAnchor)> = first_seen
            .into_iter()
            .map(|(value, (matches, anchor))| (value, matches, anchor))
            .collect();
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
        let mut idx = 0;
        while idx < ordered.len() && values.len() < MAX_WORKSPACE_VALUES {
            let group_addr = ordered[idx].2.address;
            let mut end = idx + 1;
            while end < ordered.len() && ordered[end].2.address == group_addr {
                end += 1;
            }
            if end - idx == 1 {
                values.push((ordered[idx].0.clone(), ordered[idx].1));
            } else {
                let mut remaining: HashSet<&str> = ordered[idx..end]
                    .iter()
                    .map(|(value, _, _)| value.as_str())
                    .collect();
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
                    for (value, matches, _) in &ordered[idx..end] {
                        if remaining.remove(value.as_str()) {
                            values.push((value.clone(), *matches));
                            if values.len() == MAX_WORKSPACE_VALUES {
                                break;
                            }
                        }
                    }
                }
            }
            idx = end;
        }
        Ok((values, total_distinct > MAX_WORKSPACE_VALUES))
    }
}

#[allow(clippy::too_many_arguments)]
fn aggregate_segment_for_archive_plan(
    segment_ord: SegmentOrdinal,
    segment: &SegmentReader,
    fields: Fields,
    use_sparse_session_postings: bool,
    unfiltered: bool,
    start: usize,
    end: usize,
    since_unix_ms: Option<i64>,
    until_unix_ms: Option<i64>,
    workspace_needle: Option<&AsciiFoldSubstring>,
    uuid_to_sel: &HashMap<Uuid, usize>,
    selected: &mut [ArchiveSelectedSession],
    aggregate_scope: &mut ArchiveSelectionScopeCounts,
    page_states: &mut [PageSessionState],
) -> Result<()> {
    let fast = segment.fast_fields();
    let session_high = fast.u64(SESSION_ID_HIGH_FIELD)?;
    let session_low = fast.u64(SESSION_ID_LOW_FIELD)?;
    let event_high = fast.u64(EVENT_ID_HIGH_FIELD)?;
    let event_low = fast.u64(EVENT_ID_LOW_FIELD)?;
    let event_sequence = fast.u64(EVENT_SEQUENCE_FIELD)?;
    let occurred_at = fast.i64(OCCURRED_AT_UNIX_MS_FIELD)?;
    let encoded_bytes = fast.u64(CORE_RECORD_ENCODED_BYTES_FIELD)?;

    if use_sparse_session_postings {
        let session_inverted = segment.inverted_index(fields.session_id)?;
        let mut selected_docs: Vec<(DocId, usize)> = Vec::new();
        for (sel_idx, entry) in selected.iter().enumerate() {
            let term =
                Term::from_field_text(fields.session_id, &entry.session_id.as_uuid().to_string());
            let Some(mut postings) =
                session_inverted.read_postings(&term, IndexRecordOption::Basic)?
            else {
                continue;
            };
            let mut doc = postings.doc();
            while doc != TERMINATED {
                if !segment.is_deleted(doc) {
                    selected_docs.push((doc, sel_idx));
                }
                doc = postings.advance();
            }
        }
        if selected_docs.is_empty() {
            return Ok(());
        }
        selected_docs.sort_unstable_by_key(|&(doc, _)| doc);
        selected_docs.dedup_by_key(|entry| entry.0);

        let mut doc_ws_flags = vec![0_u8; selected_docs.len()];
        for &(doc, sel_idx) in &selected_docs {
            record_selected_doc(
                segment_ord,
                doc,
                sel_idx,
                start,
                end,
                unfiltered,
                since_unix_ms,
                until_unix_ms,
                &encoded_bytes,
                &occurred_at,
                &event_sequence,
                &event_high,
                &event_low,
                selected,
                aggregate_scope,
                page_states,
            )?;
        }

        let max_target_doc = selected_docs.last().map(|&(doc, _)| doc).unwrap_or(0);
        for field in workspace_fact_fields(fields) {
            let inverted = segment.inverted_index(field)?;
            let mut terms = inverted.terms().stream()?;
            while terms.advance() {
                let key = terms.key();
                let value_str = std::str::from_utf8(key)
                    .map_err(|_| IndexError::InvalidStoredDocumentField("literal_fact"))?;
                let matches = workspace_needle
                    .as_ref()
                    .is_none_or(|needle| needle.matches(key));
                let bit = WS_KNOWN | if matches { WS_MATCHED } else { WS_OTHER };
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)?;
                let mut doc = postings.doc();
                for (pos, &(target_doc, sel_idx)) in selected_docs.iter().enumerate() {
                    if doc == TERMINATED || doc > max_target_doc {
                        break;
                    }
                    if doc < target_doc {
                        doc = postings.seek(target_doc);
                    }
                    if doc == target_doc {
                        doc_ws_flags[pos] |= bit;
                        if sel_idx >= start && sel_idx < end {
                            record_page_workspace_hit(
                                &mut page_states[sel_idx - start],
                                value_str,
                                matches,
                                read_doc_anchor(
                                    segment_ord,
                                    doc,
                                    &event_sequence,
                                    &occurred_at,
                                    &event_high,
                                    &event_low,
                                )?,
                            );
                        }
                    }
                }
            }
        }

        for (pos, &(_, sel_idx)) in selected_docs.iter().enumerate() {
            apply_workspace_flags(
                doc_ws_flags[pos],
                sel_idx,
                start,
                end,
                aggregate_scope,
                page_states,
            );
        }
    } else {
        let max_doc = usize::try_from(segment.max_doc()).map_err(|_| IndexError::CountOverflow)?;
        let mut doc_to_sel = vec![u32::MAX; max_doc];
        let mut any_selected = false;

        for doc in 0..segment.max_doc() {
            if segment.is_deleted(doc) {
                continue;
            }
            let (Some(high), Some(low)) = (session_high.first(doc), session_low.first(doc)) else {
                return Err(IndexError::InvalidStoredDocumentField(
                    SESSION_ID_HIGH_FIELD,
                ));
            };
            let session_uuid = Uuid::from_u128((u128::from(high) << 64) | u128::from(low));
            let Some(&sel_idx) = uuid_to_sel.get(&session_uuid) else {
                continue;
            };
            any_selected = true;
            doc_to_sel[doc as usize] =
                u32::try_from(sel_idx).map_err(|_| IndexError::CountOverflow)?;
            record_selected_doc(
                segment_ord,
                doc,
                sel_idx,
                start,
                end,
                unfiltered,
                since_unix_ms,
                until_unix_ms,
                &encoded_bytes,
                &occurred_at,
                &event_sequence,
                &event_high,
                &event_low,
                selected,
                aggregate_scope,
                page_states,
            )?;
        }

        if !any_selected {
            return Ok(());
        }

        let mut doc_ws_flags = vec![0_u8; max_doc];
        for field in workspace_fact_fields(fields) {
            let inverted = segment.inverted_index(field)?;
            let mut terms = inverted.terms().stream()?;
            while terms.advance() {
                let key = terms.key();
                let value_str = std::str::from_utf8(key)
                    .map_err(|_| IndexError::InvalidStoredDocumentField("literal_fact"))?;
                let matches = workspace_needle
                    .as_ref()
                    .is_none_or(|needle| needle.matches(key));
                let bit = WS_KNOWN | if matches { WS_MATCHED } else { WS_OTHER };
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)?;
                let mut doc = postings.doc();
                while doc != TERMINATED {
                    let sel_raw = doc_to_sel[doc as usize];
                    if sel_raw != u32::MAX {
                        doc_ws_flags[doc as usize] |= bit;
                        let sel_idx = sel_raw as usize;
                        if sel_idx >= start && sel_idx < end {
                            record_page_workspace_hit(
                                &mut page_states[sel_idx - start],
                                value_str,
                                matches,
                                read_doc_anchor(
                                    segment_ord,
                                    doc,
                                    &event_sequence,
                                    &occurred_at,
                                    &event_high,
                                    &event_low,
                                )?,
                            );
                        }
                    }
                    doc = postings.advance();
                }
            }
        }

        for (doc_idx, &sel_raw) in doc_to_sel.iter().enumerate() {
            if sel_raw != u32::MAX {
                apply_workspace_flags(
                    doc_ws_flags[doc_idx],
                    sel_raw as usize,
                    start,
                    end,
                    aggregate_scope,
                    page_states,
                );
            }
        }
    }
    Ok(())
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

fn workspace_fact_fields(fields: Fields) -> [Field; 4] {
    [
        fields.fact_workspace,
        fields.fact_session_cwd,
        fields.fact_tool_workdir,
        fields.fact_project,
    ]
}

fn validate_archive_plan_fast_fields(searcher: &tantivy::Searcher) -> Result<()> {
    for segment in searcher.segment_readers() {
        let fast = segment.fast_fields();
        fast.u64(SESSION_ID_HIGH_FIELD)?;
        fast.u64(SESSION_ID_LOW_FIELD)?;
        fast.u64(EVENT_ID_HIGH_FIELD)?;
        fast.u64(EVENT_ID_LOW_FIELD)?;
        fast.u64(EVENT_SEQUENCE_FIELD)?;
        fast.i64(OCCURRED_AT_UNIX_MS_FIELD)?;
        fast.u64(CORE_RECORD_ENCODED_BYTES_FIELD)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_selected_doc(
    segment_ord: SegmentOrdinal,
    doc: DocId,
    sel_idx: usize,
    start: usize,
    end: usize,
    unfiltered: bool,
    since_unix_ms: Option<i64>,
    until_unix_ms: Option<i64>,
    encoded_bytes_col: &tantivy::columnar::Column<u64>,
    occurred_at_col: &tantivy::columnar::Column<i64>,
    event_sequence_col: &tantivy::columnar::Column<u64>,
    event_high_col: &tantivy::columnar::Column<u64>,
    event_low_col: &tantivy::columnar::Column<u64>,
    selected: &mut [ArchiveSelectedSession],
    aggregate_scope: &mut ArchiveSelectionScopeCounts,
    page_states: &mut [PageSessionState],
) -> Result<()> {
    let encoded = encoded_bytes_col
        .first(doc)
        .ok_or(IndexError::InvalidStoredDocumentField(
            CORE_RECORD_ENCODED_BYTES_FIELD,
        ))?;
    let encoded_usize = usize::try_from(encoded).map_err(|_| IndexError::CountOverflow)?;
    if encoded_usize == 0 || encoded_usize > MAX_ENCODED_CORE_RECORD_BYTES {
        return Err(IndexError::InvalidStoredDocumentField(
            CORE_RECORD_ENCODED_BYTES_FIELD,
        ));
    }
    let line_bytes = encoded.checked_add(1).ok_or(IndexError::CountOverflow)?;
    selected[sel_idx].native_member_bytes = selected[sel_idx]
        .native_member_bytes
        .checked_add(line_bytes)
        .ok_or(IndexError::CountOverflow)?;
    aggregate_scope.retained_records += 1;
    if unfiltered {
        selected[sel_idx].matched_records += 1;
        aggregate_scope.matched_records += 1;
    }
    let occurred_at = occurred_at_col.first(doc);
    let (before, after_w, untimed) = match occurred_at {
        Some(time) => (
            u64::from(since_unix_ms.is_some_and(|since| time < since)),
            u64::from(until_unix_ms.is_some_and(|until| time >= until)),
            0_u64,
        ),
        None => (0_u64, 0_u64, 1_u64),
    };
    aggregate_scope.records_before_window += before;
    aggregate_scope.records_after_window += after_w;
    aggregate_scope.untimed_records += untimed;

    if sel_idx >= start && sel_idx < end {
        let state = &mut page_states[sel_idx - start];
        state.scope.retained_records += 1;
        if unfiltered {
            state.scope.matched_records += 1;
        }
        state.scope.records_before_window += before;
        state.scope.records_after_window += after_w;
        state.scope.untimed_records += untimed;
        if let Some(time) = occurred_at {
            state.first_occurred_at_unix_ms = Some(
                state
                    .first_occurred_at_unix_ms
                    .map_or(time, |old| old.min(time)),
            );
            state.last_occurred_at_unix_ms = Some(
                state
                    .last_occurred_at_unix_ms
                    .map_or(time, |old| old.max(time)),
            );
        }
        let anchor = read_doc_anchor(
            segment_ord,
            doc,
            event_sequence_col,
            occurred_at_col,
            event_high_col,
            event_low_col,
        )?;
        match state.first_event {
            Some(existing) if !anchor.is_earlier_than(existing) => {}
            _ => state.first_event = Some(anchor),
        }
    }
    Ok(())
}

fn read_doc_anchor(
    segment_ord: SegmentOrdinal,
    doc: DocId,
    event_sequence_col: &tantivy::columnar::Column<u64>,
    occurred_at_col: &tantivy::columnar::Column<i64>,
    event_high_col: &tantivy::columnar::Column<u64>,
    event_low_col: &tantivy::columnar::Column<u64>,
) -> Result<DocAnchor> {
    let (Some(seq), Some(high), Some(low)) = (
        event_sequence_col.first(doc),
        event_high_col.first(doc),
        event_low_col.first(doc),
    ) else {
        return Err(IndexError::InvalidStoredDocumentField(EVENT_ID_HIGH_FIELD));
    };
    Ok(DocAnchor {
        event_sequence: seq,
        occurred_at_unix_ms: occurred_at_col.first(doc),
        event_id: Uuid::from_u128((u128::from(high) << 64) | u128::from(low)),
        address: DocAddress::new(segment_ord, doc),
    })
}

fn record_page_workspace_hit(
    state: &mut PageSessionState,
    value: &str,
    matches: bool,
    anchor: DocAnchor,
) {
    if let Some((_, existing_anchor)) = state.workspace_first_seen.get_mut(value) {
        if anchor.is_earlier_than(*existing_anchor) {
            *existing_anchor = anchor;
        }
    } else {
        state
            .workspace_first_seen
            .insert(value.to_owned(), (matches, anchor));
    }
}

fn apply_workspace_flags(
    flags: u8,
    sel_idx: usize,
    start: usize,
    end: usize,
    aggregate_scope: &mut ArchiveSelectionScopeCounts,
    page_states: &mut [PageSessionState],
) {
    let known = (flags & WS_KNOWN) != 0;
    let matched = (flags & WS_MATCHED) != 0;
    let other = (flags & WS_OTHER) != 0;
    let without = u64::from(!known);
    let outside = u64::from(known && !matched);
    let with_other = u64::from(other);

    aggregate_scope.records_without_workspace += without;
    aggregate_scope.records_outside_workspace += outside;
    aggregate_scope.records_with_other_workspaces += with_other;
    if sel_idx >= start && sel_idx < end {
        let state = &mut page_states[sel_idx - start];
        state.scope.records_without_workspace += without;
        state.scope.records_outside_workspace += outside;
        state.scope.records_with_other_workspaces += with_other;
    }
}

fn doc_bit_is_set(bits: &[u64], doc: DocId) -> bool {
    let idx = doc as usize;
    bits.get(idx / 64)
        .is_some_and(|word| (word & (1_u64 << (idx % 64))) != 0)
}

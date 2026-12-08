use std::{collections::HashMap, sync::Arc};

use super::{ArchiveSelectedSession, ArchiveSelectionScopeCounts, MAX_WORKSPACE_VALUES};
use crate::*;

pub(super) const SPARSE_SESSION_THRESHOLD: usize = 256;
const WS_KNOWN: u8 = 0b001;
const WS_MATCHED: u8 = 0b010;
const WS_OTHER: u8 = 0b100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DocAnchor {
    pub(super) event_sequence: u64,
    pub(super) occurred_at_unix_ms: Option<i64>,
    pub(super) event_id: Uuid,
    pub(super) address: DocAddress,
}

impl DocAnchor {
    pub(super) fn is_earlier_than(self, other: Self) -> bool {
        (self.event_sequence, self.occurred_at_unix_ms, self.event_id)
            < (
                other.event_sequence,
                other.occurred_at_unix_ms,
                other.event_id,
            )
    }
}

#[derive(Default)]
pub(super) struct WorkspaceFirstSeen {
    pub(super) entries: Vec<(String, bool, DocAnchor)>,
    pub(super) total_distinct: usize,
    pub(super) tie_anchor: Option<DocAnchor>,
}

#[derive(Default)]
pub(super) struct PageSessionState {
    pub(super) first_event: Option<DocAnchor>,
    pub(super) first_occurred_at_unix_ms: Option<i64>,
    pub(super) last_occurred_at_unix_ms: Option<i64>,
    pub(super) scope: ArchiveSelectionScopeCounts,
    pub(super) workspace_first_seen: WorkspaceFirstSeen,
}

pub(super) fn validate_archive_plan_fast_fields(searcher: &tantivy::Searcher) -> Result<()> {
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
pub(super) fn collect_matched_session_counts<C, E>(
    searcher: &tantivy::Searcher,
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
        Some(needle) => Some(Arc::new(build_substring_bitsets(
            searcher,
            &workspace_fact_fields(fields),
            needle,
            control,
        )?)),
        None => None,
    };
    let file_bitsets = match file_needle {
        Some(needle) => Some(Arc::new(build_substring_bitsets(
            searcher,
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
    let weight = query
        .weight(tantivy::query::EnableScoring::disabled_from_searcher(
            searcher,
        ))
        .map_err(IndexError::from)?;
    let mut counts: HashMap<Uuid, u64> = HashMap::new();
    let mut steps = 0_u64;
    for (segment_ord, segment) in searcher.segment_readers().iter().enumerate() {
        control()?;
        let mut scorer = weight.scorer(segment, 1.0).map_err(IndexError::from)?;
        let alive = segment.alive_bitset();
        let fast = segment.fast_fields();
        let session_high = fast.u64(SESSION_ID_HIGH_FIELD).map_err(IndexError::from)?;
        let session_low = fast.u64(SESSION_ID_LOW_FIELD).map_err(IndexError::from)?;
        let mut doc = scorer.doc();
        while doc != TERMINATED {
            if steps & 0xfff == 0 {
                control()?;
            }
            steps = steps.wrapping_add(1);
            let workspace_match = workspace_bitsets.as_ref().is_none_or(|bitsets| {
                bitsets
                    .get(segment_ord)
                    .and_then(Option::as_ref)
                    .is_some_and(|bits| doc_bit_is_set(bits, doc))
            });
            let file_match = file_bitsets.as_ref().is_none_or(|bitsets| {
                bitsets
                    .get(segment_ord)
                    .and_then(Option::as_ref)
                    .is_some_and(|bits| doc_bit_is_set(bits, doc))
            });
            if alive.is_none_or(|bits| bits.is_alive(doc)) && workspace_match && file_match {
                let (Some(high), Some(low)) = (session_high.first(doc), session_low.first(doc))
                else {
                    return Err(
                        IndexError::InvalidStoredDocumentField(SESSION_ID_HIGH_FIELD).into(),
                    );
                };
                let session_id = Uuid::from_u128((u128::from(high) << 64) | u128::from(low));
                if admitted.contains_key(&session_id) {
                    let entry = counts.entry(session_id).or_insert(0);
                    *entry = (*entry).saturating_add(1);
                }
            }
            doc = scorer.advance();
        }
    }
    Ok(counts)
}

fn build_substring_bitsets<C, E>(
    searcher: &tantivy::Searcher,
    target_fields: &[Field],
    needle: &AsciiFoldSubstring,
    control: &mut C,
) -> std::result::Result<Vec<Option<Arc<Vec<u64>>>>, E>
where
    C: FnMut() -> std::result::Result<(), E>,
    E: From<IndexError>,
{
    let mut bitsets = Vec::with_capacity(searcher.segment_readers().len());
    for segment in searcher.segment_readers() {
        control()?;
        let word_count = usize::try_from(segment.max_doc())
            .map_err(|_| IndexError::CountOverflow)?
            .div_ceil(u64::BITS as usize);
        let mut bits = vec![0_u64; word_count];
        let mut any = false;
        let mut steps = 0_u64;
        for &field in target_fields {
            let inverted = segment.inverted_index(field).map_err(IndexError::from)?;
            let mut terms = inverted.terms().stream().map_err(IndexError::from)?;
            while terms.advance() {
                if steps & 0xfff == 0 {
                    control()?;
                }
                steps = steps.wrapping_add(1);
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
                    if steps & 0xfff == 0 {
                        control()?;
                    }
                    steps = steps.wrapping_add(1);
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

#[allow(clippy::too_many_arguments)]
pub(super) fn aggregate_segment_for_archive_plan<C, E>(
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
    control: &mut C,
) -> std::result::Result<(), E>
where
    C: FnMut() -> std::result::Result<(), E>,
    E: From<IndexError>,
{
    let fast = segment.fast_fields();
    let session_high = fast.u64(SESSION_ID_HIGH_FIELD).map_err(IndexError::from)?;
    let session_low = fast.u64(SESSION_ID_LOW_FIELD).map_err(IndexError::from)?;
    let event_high = fast.u64(EVENT_ID_HIGH_FIELD).map_err(IndexError::from)?;
    let event_low = fast.u64(EVENT_ID_LOW_FIELD).map_err(IndexError::from)?;
    let event_sequence = fast.u64(EVENT_SEQUENCE_FIELD).map_err(IndexError::from)?;
    let occurred_at = fast
        .i64(OCCURRED_AT_UNIX_MS_FIELD)
        .map_err(IndexError::from)?;
    let encoded_bytes = fast
        .u64(CORE_RECORD_ENCODED_BYTES_FIELD)
        .map_err(IndexError::from)?;

    if use_sparse_session_postings {
        let session_inverted = segment
            .inverted_index(fields.session_id)
            .map_err(IndexError::from)?;
        let mut selected_docs: Vec<(DocId, usize)> = Vec::new();
        let mut selected_steps = 0_u64;
        for (sel_idx, entry) in selected.iter().enumerate() {
            let term =
                Term::from_field_text(fields.session_id, &entry.session_id.as_uuid().to_string());
            let Some(mut postings) = session_inverted
                .read_postings(&term, IndexRecordOption::Basic)
                .map_err(IndexError::from)?
            else {
                continue;
            };
            let mut doc = postings.doc();
            while doc != TERMINATED {
                if selected_steps & 0xfff == 0 {
                    control()?;
                }
                selected_steps = selected_steps.wrapping_add(1);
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
        for (pos, &(doc, sel_idx)) in selected_docs.iter().enumerate() {
            if pos & 0xfff == 0 {
                control()?;
            }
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
        let mut workspace_steps = 0_u64;
        for field in workspace_fact_fields(fields) {
            let inverted = segment.inverted_index(field).map_err(IndexError::from)?;
            let mut terms = inverted.terms().stream().map_err(IndexError::from)?;
            while terms.advance() {
                if workspace_steps & 0xfff == 0 {
                    control()?;
                }
                workspace_steps = workspace_steps.wrapping_add(1);
                let key = terms.key();
                let matches = workspace_needle
                    .as_ref()
                    .is_none_or(|needle| needle.matches(key));
                let bit = WS_KNOWN | if matches { WS_MATCHED } else { WS_OTHER };
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)
                    .map_err(IndexError::from)?;
                let mut doc = postings.doc();
                for (pos, &(target_doc, _)) in selected_docs.iter().enumerate() {
                    if workspace_steps & 0xfff == 0 {
                        control()?;
                    }
                    workspace_steps = workspace_steps.wrapping_add(1);
                    if doc == TERMINATED || doc > max_target_doc {
                        break;
                    }
                    if doc < target_doc {
                        doc = postings.seek(target_doc);
                    }
                    if doc == target_doc {
                        doc_ws_flags[pos] |= bit;
                    }
                }
            }
        }

        for (pos, &(_, sel_idx)) in selected_docs.iter().enumerate() {
            if pos & 0xfff == 0 {
                control()?;
            }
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
            if doc & 0xfff == 0 {
                control()?;
            }
            if segment.is_deleted(doc) {
                continue;
            }
            let (Some(high), Some(low)) = (session_high.first(doc), session_low.first(doc)) else {
                return Err(IndexError::InvalidStoredDocumentField(SESSION_ID_HIGH_FIELD).into());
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
        let mut workspace_steps = 0_u64;
        for field in workspace_fact_fields(fields) {
            let inverted = segment.inverted_index(field).map_err(IndexError::from)?;
            let mut terms = inverted.terms().stream().map_err(IndexError::from)?;
            while terms.advance() {
                if workspace_steps & 0xfff == 0 {
                    control()?;
                }
                workspace_steps = workspace_steps.wrapping_add(1);
                let key = terms.key();
                let matches = workspace_needle
                    .as_ref()
                    .is_none_or(|needle| needle.matches(key));
                let bit = WS_KNOWN | if matches { WS_MATCHED } else { WS_OTHER };
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)
                    .map_err(IndexError::from)?;
                let mut doc = postings.doc();
                while doc != TERMINATED {
                    if workspace_steps & 0xfff == 0 {
                        control()?;
                    }
                    workspace_steps = workspace_steps.wrapping_add(1);
                    let sel_raw = doc_to_sel[doc as usize];
                    if sel_raw != u32::MAX {
                        doc_ws_flags[doc as usize] |= bit;
                    }
                    doc = postings.advance();
                }
            }
        }

        for (doc_idx, &sel_raw) in doc_to_sel.iter().enumerate() {
            if doc_idx & 0xfff == 0 {
                control()?;
            }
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

fn workspace_fact_fields(fields: Fields) -> [Field; 4] {
    [
        fields.fact_workspace,
        fields.fact_session_cwd,
        fields.fact_tool_workdir,
        fields.fact_project,
    ]
}

struct WorkspaceTermMerger<'a> {
    mergers: Vec<TermMerger<'a>>,
    active: Vec<bool>,
    current_fields: Vec<usize>,
    current_key: Vec<u8>,
    initialized: bool,
}

impl<'a> WorkspaceTermMerger<'a> {
    fn new(mergers: Vec<TermMerger<'a>>) -> Self {
        let active = vec![false; mergers.len()];
        Self {
            mergers,
            active,
            current_fields: Vec::new(),
            current_key: Vec::new(),
            initialized: false,
        }
    }

    fn advance(&mut self) -> bool {
        for field in self.current_fields.drain(..) {
            self.active[field] = self.mergers[field].advance();
        }
        if !self.initialized {
            for field in 0..self.mergers.len() {
                self.active[field] = self.mergers[field].advance();
            }
            self.initialized = true;
        }
        let Some(key) = self
            .active
            .iter()
            .enumerate()
            .filter(|(_, active)| **active)
            .map(|(field, _)| (field, self.mergers[field].key()))
            .map(|(_, key)| key)
            .min()
        else {
            return false;
        };
        self.current_key.clear();
        self.current_key.extend_from_slice(key);
        self.current_fields = self
            .active
            .iter()
            .enumerate()
            .filter_map(|(field, active)| {
                (*active && self.mergers[field].key() == self.current_key.as_slice())
                    .then_some(field)
            })
            .collect();
        true
    }

    fn key(&self) -> &[u8] {
        &self.current_key
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_workspace_first_seen<C, E>(
    searcher: &tantivy::Searcher,
    fields: Fields,
    start: usize,
    end: usize,
    uuid_to_sel: &HashMap<Uuid, usize>,
    page_states: &mut [PageSessionState],
    workspace_needle: Option<&AsciiFoldSubstring>,
    control: &mut C,
) -> std::result::Result<(), E>
where
    C: FnMut() -> std::result::Result<(), E>,
    E: From<IndexError>,
{
    let segments = searcher.segment_readers();
    let workspace_fields = workspace_fact_fields(fields);
    let inverted_indexes: Vec<Vec<_>> = workspace_fields
        .iter()
        .map(|&field| {
            segments
                .iter()
                .map(|segment| segment.inverted_index(field).map_err(IndexError::from))
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .collect::<std::result::Result<_, _>>()?;
    let mergers = inverted_indexes
        .iter()
        .map(|field_indexes| {
            let streams = field_indexes
                .iter()
                .map(|inverted| inverted.terms().stream().map_err(IndexError::from))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(TermMerger::new(streams))
        })
        .collect::<std::result::Result<Vec<_>, E>>()?;
    let mut terms = WorkspaceTermMerger::new(mergers);
    let mut steps = 0_u64;
    while terms.advance() {
        if steps & 0xfff == 0 {
            control()?;
        }
        steps = steps.wrapping_add(1);
        let key = terms.key();
        let value = std::str::from_utf8(key)
            .map_err(|_| IndexError::InvalidStoredDocumentField("literal_fact"))?
            .to_owned();
        let matches = workspace_needle.is_none_or(|needle| needle.matches(key));
        let mut earliest_by_session: HashMap<usize, DocAnchor> = HashMap::new();
        for &field_idx in &terms.current_fields {
            for (segment_idx, term_info) in
                terms.mergers[field_idx].current_segment_ords_and_term_infos()
            {
                let segment = segments
                    .get(segment_idx)
                    .ok_or(IndexError::InvalidStoredDocumentField("literal_fact"))?;
                let inverted = inverted_indexes
                    .get(field_idx)
                    .and_then(|indexes| indexes.get(segment_idx))
                    .ok_or(IndexError::InvalidStoredDocumentField("literal_fact"))?;
                let mut postings = inverted
                    .read_postings_from_terminfo(&term_info, IndexRecordOption::Basic)
                    .map_err(IndexError::from)?;
                let segment_ord =
                    SegmentOrdinal::try_from(segment_idx).map_err(|_| IndexError::CountOverflow)?;
                let fast = segment.fast_fields();
                let event_sequence = fast.u64(EVENT_SEQUENCE_FIELD).map_err(IndexError::from)?;
                let occurred_at = fast
                    .i64(OCCURRED_AT_UNIX_MS_FIELD)
                    .map_err(IndexError::from)?;
                let event_high = fast.u64(EVENT_ID_HIGH_FIELD).map_err(IndexError::from)?;
                let event_low = fast.u64(EVENT_ID_LOW_FIELD).map_err(IndexError::from)?;
                let session_high = fast.u64(SESSION_ID_HIGH_FIELD).map_err(IndexError::from)?;
                let session_low = fast.u64(SESSION_ID_LOW_FIELD).map_err(IndexError::from)?;
                let mut doc = postings.doc();
                while doc != TERMINATED {
                    if steps & 0xfff == 0 {
                        control()?;
                    }
                    steps = steps.wrapping_add(1);
                    if !segment.is_deleted(doc) {
                        let (Some(high), Some(low)) =
                            (session_high.first(doc), session_low.first(doc))
                        else {
                            return Err(IndexError::InvalidStoredDocumentField(
                                SESSION_ID_HIGH_FIELD,
                            )
                            .into());
                        };
                        let session_uuid =
                            Uuid::from_u128((u128::from(high) << 64) | u128::from(low));
                        if let Some(&sel_idx) = uuid_to_sel.get(&session_uuid) {
                            if sel_idx >= start && sel_idx < end {
                                let anchor = read_doc_anchor(
                                    segment_ord,
                                    doc,
                                    &event_sequence,
                                    &occurred_at,
                                    &event_high,
                                    &event_low,
                                )?;
                                earliest_by_session
                                    .entry(sel_idx - start)
                                    .and_modify(|existing| {
                                        if anchor.is_earlier_than(*existing) {
                                            *existing = anchor;
                                        }
                                    })
                                    .or_insert(anchor);
                            }
                        }
                    }
                    doc = postings.advance();
                }
            }
        }
        for (page_idx, anchor) in earliest_by_session {
            record_page_workspace_hit(&mut page_states[page_idx], &value, matches, anchor);
        }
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
    let workspace = &mut state.workspace_first_seen;
    if let Some((_, existing_matches, existing_anchor)) = workspace
        .entries
        .iter_mut()
        .find(|(existing, _, _)| existing == value)
    {
        if anchor.is_earlier_than(*existing_anchor) {
            *existing_anchor = anchor;
            *existing_matches = matches;
        }
        return;
    }
    workspace.total_distinct = workspace.total_distinct.saturating_add(1);
    if let Some(tie_anchor) = workspace.tie_anchor {
        if anchor.is_earlier_than(tie_anchor) {
            workspace.entries.push((value.to_owned(), matches, anchor));
            workspace.entries.sort_by_key(|(_, _, existing)| {
                (
                    existing.event_sequence,
                    existing.occurred_at_unix_ms,
                    existing.event_id,
                )
            });
            if workspace.entries.len() == MAX_WORKSPACE_VALUES {
                workspace.tie_anchor = None;
            }
        }
        return;
    }
    if workspace.entries.len() < MAX_WORKSPACE_VALUES {
        workspace.entries.push((value.to_owned(), matches, anchor));
        return;
    }
    workspace.entries.sort_by_key(|(_, _, existing)| {
        (
            existing.event_sequence,
            existing.occurred_at_unix_ms,
            existing.event_id,
        )
    });
    let worst = workspace.entries.last().map(|(_, _, existing)| *existing);
    if let Some(worst) = worst {
        if anchor.is_earlier_than(worst) {
            workspace.entries.push((value.to_owned(), matches, anchor));
            workspace.entries.sort_by_key(|(_, _, existing)| {
                (
                    existing.event_sequence,
                    existing.occurred_at_unix_ms,
                    existing.event_id,
                )
            });
            let cutoff = workspace.entries[MAX_WORKSPACE_VALUES].2;
            let tied_cutoff = workspace
                .entries
                .iter()
                .filter(|(_, _, existing)| *existing == cutoff)
                .count()
                > 1;
            workspace.entries.truncate(MAX_WORKSPACE_VALUES);
            if tied_cutoff {
                workspace
                    .entries
                    .retain(|(_, _, existing)| *existing != cutoff);
                workspace.tie_anchor = Some(cutoff);
            }
        } else if anchor == worst {
            workspace
                .entries
                .retain(|(_, _, existing)| *existing != worst);
            workspace.tie_anchor = Some(worst);
        }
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

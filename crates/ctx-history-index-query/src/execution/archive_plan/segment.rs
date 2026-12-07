use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use super::{ArchiveSelectedSession, ArchiveSelectionScopeCounts};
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
pub(super) struct PageSessionState {
    pub(super) first_event: Option<DocAnchor>,
    pub(super) first_occurred_at_unix_ms: Option<i64>,
    pub(super) last_occurred_at_unix_ms: Option<i64>,
    pub(super) scope: ArchiveSelectionScopeCounts,
    pub(super) workspace_first_seen: HashMap<String, (bool, DocAnchor)>,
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
    let collector = MatchedSessionCountsCollector {
        admitted: Arc::new(admitted.keys().copied().collect()),
        workspace_bitsets,
        file_bitsets,
    };
    let counts = searcher
        .search(query.as_ref(), &collector)
        .map_err(IndexError::from)??;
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

#[allow(clippy::too_many_arguments)]
pub(super) fn aggregate_segment_for_archive_plan(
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

fn workspace_fact_fields(fields: Fields) -> [Field; 4] {
    [
        fields.fact_workspace,
        fields.fact_session_cwd,
        fields.fact_tool_workdir,
        fields.fact_project,
    ]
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

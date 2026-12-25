use super::*;

mod archive_plan;
mod grouping;
mod lineage;
mod logical_sessions;
mod lookup;
pub use logical_sessions::ArchiveLogicalSessions;
pub(crate) use logical_sessions::LogicalSessions;
mod pages;
mod search;
mod session_list;
mod sessions;

pub use archive_plan::{
    ArchivePreviewConversation, ArchiveSelectedSession, ArchiveSelectionPlan,
    ArchiveSelectionScopeCounts,
};

impl VerifiedIndex {
    /// Counts distinct live session identities from the merged Tantivy term
    /// dictionaries without reading stored event bodies.
    pub fn session_count(&self) -> Result<u64> {
        let session_id = fields_from_schema(self.searcher.schema())?.session_id;
        let segments = self.searcher.segment_readers();
        let inverted_indexes = segments
            .iter()
            .map(|segment| segment.inverted_index(session_id))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let streams = inverted_indexes
            .iter()
            .map(|inverted| inverted.terms().stream())
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut merged = TermMerger::new(streams);
        let mut count = 0_u64;
        while merged.advance() {
            let mut has_live_posting = false;
            for (segment_ord, term_info) in merged.current_segment_ords_and_term_infos() {
                let inverted = inverted_indexes.get(segment_ord).ok_or(
                    IndexError::InvalidStoredDocumentField(SESSION_ID_HIGH_FIELD),
                )?;
                let segment =
                    segments
                        .get(segment_ord)
                        .ok_or(IndexError::InvalidStoredDocumentField(
                            SESSION_ID_HIGH_FIELD,
                        ))?;
                let mut postings =
                    inverted.read_postings_from_terminfo(&term_info, IndexRecordOption::Basic)?;
                let mut doc_id = postings.doc();
                while doc_id != TERMINATED {
                    if !segment.is_deleted(doc_id) {
                        has_live_posting = true;
                        break;
                    }
                    doc_id = postings.advance();
                }
                if has_live_posting {
                    break;
                }
            }
            if has_live_posting {
                count = count.checked_add(1).ok_or(IndexError::CountOverflow)?;
            }
        }
        let aliases = u64::try_from(self.logical_sessions()?.removed_session_rows())
            .map_err(|_| IndexError::CountOverflow)?;
        count.checked_sub(aliases).ok_or(IndexError::CountOverflow)
    }

    /// Counts live records of one exact event type without reading stored
    /// event bodies.
    pub fn event_type_count(&self, event_type: &str) -> Result<u64> {
        let event_type_field = fields_from_schema(self.searcher.schema())?.event_type;
        let query = TermQuery::new(
            Term::from_field_text(event_type_field, event_type),
            IndexRecordOption::Basic,
        );
        u64::try_from(self.searcher.search(&query, &Count)?).map_err(|_| IndexError::CountOverflow)
    }

    /// Returns whether this generation contains at least one live document with
    /// the exact `source_format` term using only Tantivy inverted indexes.
    pub fn has_source_format(&self, source_format: &str) -> Result<bool> {
        let field = fields_from_schema(self.searcher.schema())?.source_format;
        let term = Term::from_field_text(field, source_format);
        for segment in self.searcher.segment_readers() {
            let inverted = segment.inverted_index(field)?;
            let Some(mut postings) = inverted.read_postings(&term, IndexRecordOption::Basic)?
            else {
                continue;
            };
            let mut doc_id = postings.doc();
            while doc_id != TERMINATED {
                if !segment.is_deleted(doc_id) {
                    return Ok(true);
                }
                doc_id = postings.advance();
            }
        }
        Ok(false)
    }

    fn event_records_for_query(
        &self,
        query: &dyn Query,
        fields: Fields,
    ) -> Result<Vec<EventRecord>> {
        let addresses = self.searcher.search(query, &DocSetCollector)?;
        let mut events = Vec::with_capacity(addresses.len());
        for address in addresses {
            events.push(self.event_record(address, fields)?);
        }
        Ok(events)
    }

    fn core_event_records_for_query(
        &self,
        query: &dyn Query,
        fields: Fields,
    ) -> Result<Vec<CoreEventRecord>> {
        let addresses = self.searcher.search(query, &DocSetCollector)?;
        let mut records = Vec::with_capacity(addresses.len());
        for address in addresses {
            records.push(self.core_event_record(address, fields)?);
        }
        Ok(records)
    }

    fn validate_semantic_event_cursor(
        &self,
        cursor: &SemanticEventCursor,
    ) -> Result<StableEntityId> {
        if cursor.generation_id != self.generation_id {
            return Err(IndexError::SemanticEventCursorGenerationMismatch {
                cursor_generation: cursor.generation_id.clone(),
                pinned_generation: self.generation_id.clone(),
            });
        }
        if cursor.eligibility != SemanticEligibility::CURRENT {
            return Err(IndexError::SemanticEventCursorEligibilityMismatch);
        }
        cursor.after.validate_contract()?;
        if cursor.after.entity_kind() != StableEntityKind::Event {
            return Err(IndexError::InvalidSemanticEventCursorIdentity);
        }
        Ok(cursor.after)
    }

    fn validate_source_event_source(&self, source: &SourceKey) -> Result<()> {
        let retained = self
            .try_manifest()?
            .sources
            .iter()
            .find(|candidate| candidate.observation().source() == source)
            .ok_or_else(|| {
                IndexError::SourceEventSourceNotRetained(source.identity().to_string())
            })?;
        if !retained.observation().source().exact_descriptor_eq(source) {
            return Err(IndexError::SourceEventSourceDescriptorMismatch(
                source.identity().to_string(),
            ));
        }
        Ok(())
    }

    fn validate_source_event_cursor(
        &self,
        source: &SourceKey,
        cursor: &SourceEventCursor,
    ) -> Result<StableEntityId> {
        if cursor.generation_id != self.generation_id {
            return Err(IndexError::SourceEventCursorGenerationMismatch {
                cursor_generation: cursor.generation_id.clone(),
                pinned_generation: self.generation_id.clone(),
            });
        }
        cursor.source.validate_contract()?;
        if !cursor.source.exact_descriptor_eq(source) {
            return Err(IndexError::SourceEventCursorSourceMismatch);
        }
        cursor.after.validate_contract()?;
        if cursor.after.entity_kind() != StableEntityKind::Event
            || cursor.after.source_digest() != source.identity().digest()
            || cursor.after.source_descriptor_digest() != source.exact_descriptor_digest()
        {
            return Err(IndexError::InvalidSourceEventCursorIdentity);
        }
        Ok(cursor.after)
    }

    fn source_event_addresses_after(
        &self,
        source: &SourceKey,
        after: Option<StableEntityId>,
        capacity: usize,
    ) -> Result<Vec<EventAddressCandidate>> {
        let fields = fields_from_schema(self.searcher.schema())?;
        let source_prefix = SourceEventOrderKey::source_prefix(source);
        let range_end = SourceEventOrderKey::source_range_end(source);
        let after_bound = after
            .map(|identity| SourceEventOrderKey::source_after_bound(source, identity.digest()));
        let candidate_capacity = capacity
            .checked_mul(self.searcher.segment_readers().len())
            .ok_or(IndexError::CountOverflow)?;
        let mut candidates = Vec::with_capacity(candidate_capacity);

        for (segment_ord, segment) in self.searcher.segment_readers().iter().enumerate() {
            let inverted = segment.inverted_index(fields.source_event_order)?;
            let terms = inverted.terms();
            let mut stream = match after_bound.as_deref() {
                Some(bound) => terms.range().gt(bound).lt(&range_end).into_stream()?,
                None => terms
                    .range()
                    .ge(source_prefix)
                    .lt(&range_end)
                    .into_stream()?,
            };
            let mut segment_candidates = 0_usize;
            while segment_candidates < capacity && stream.advance() {
                #[cfg(any(test, feature = "test-support"))]
                SOURCE_EVENT_ORDER_TERM_VISITS
                    .set(SOURCE_EVENT_ORDER_TERM_VISITS.get().saturating_add(1));
                let source_order = SourceEventOrderKey::decode_for_source(source, stream.key())?;
                let mut postings = inverted
                    .read_postings_from_terminfo(stream.value(), IndexRecordOption::Basic)?;
                let mut doc_id = postings.doc();
                while doc_id != TERMINATED && segment_candidates < capacity {
                    if !segment.is_deleted(doc_id) {
                        candidates.push(EventAddressCandidate {
                            identity_digest: source_order.event_digest(),
                            address: DocAddress::new(segment_ord as u32, doc_id),
                            source_order: Some(source_order),
                        });
                        segment_candidates = segment_candidates
                            .checked_add(1)
                            .ok_or(IndexError::CountOverflow)?;
                    }
                    doc_id = postings.advance();
                }
            }
        }

        candidates.sort_by_key(|candidate| candidate.identity_digest);
        for pair in candidates.windows(2) {
            if pair[0].identity_digest == pair[1].identity_digest {
                return Err(IndexError::InvalidStoredDocumentField(
                    SOURCE_EVENT_ORDER_FIELD,
                ));
            }
        }
        Ok(candidates)
    }

    /// Walks one source's live documents in identity order and keeps the
    /// semantic candidates. Stops after `limit` candidates or `document_limit`
    /// documents, and only when another live document follows.
    fn source_semantic_addresses_after(
        &self,
        source: &SourceKey,
        after: Option<StableEntityId>,
        policy: &SemanticGenerationPolicy,
        limit: usize,
        document_limit: u64,
    ) -> Result<SourceSemanticAddresses> {
        let fields = fields_from_schema(self.searcher.schema())?;
        let other_policy;
        let eligibility = if *policy == current_semantic_generation_policy() {
            self.semantic_eligibility_postings()?
        } else {
            other_policy = self.semantic_policy_postings(policy)?;
            &other_policy
        };
        let source_prefix = SourceEventOrderKey::source_prefix(source);
        let range_end = SourceEventOrderKey::source_range_end(source);
        let after_bound = after
            .map(|identity| SourceEventOrderKey::source_after_bound(source, identity.digest()));
        let segments = self.searcher.segment_readers();
        let inverted_indexes = segments
            .iter()
            .map(|segment| segment.inverted_index(fields.source_event_order))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let streams = inverted_indexes
            .iter()
            .map(|inverted| {
                let range = inverted.terms().range();
                match after_bound.as_deref() {
                    Some(bound) => range.gt(bound),
                    None => range.ge(source_prefix),
                }
                .lt(&range_end)
                .into_stream()
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut merged = TermMerger::new(streams);
        let mut addresses = SourceSemanticAddresses {
            candidates: Vec::new(),
            documents: 0,
            last: None,
            terminal: true,
        };
        while merged.advance() {
            #[cfg(any(test, feature = "test-support"))]
            SOURCE_EVENT_ORDER_TERM_VISITS
                .set(SOURCE_EVENT_ORDER_TERM_VISITS.get().saturating_add(1));
            let order = SourceEventOrderKey::decode_for_source(source, merged.key())?;
            let Some(address) = live_term_address(
                &merged,
                &inverted_indexes,
                segments,
                SOURCE_EVENT_ORDER_FIELD,
            )?
            else {
                continue;
            };
            let candidate = EventAddressCandidate {
                identity_digest: order.event_digest(),
                address,
                source_order: Some(order),
            };
            if addresses
                .last
                .is_some_and(|last| last.identity_digest == candidate.identity_digest)
            {
                return Err(IndexError::InvalidStoredDocumentField(
                    SOURCE_EVENT_ORDER_FIELD,
                ));
            }
            if addresses.candidates.len() == limit || addresses.documents == document_limit {
                addresses.terminal = false;
                break;
            }
            addresses.documents += 1;
            addresses.last = Some(candidate);
            if eligibility.includes(address)? {
                addresses.candidates.push((candidate, addresses.documents));
            }
        }
        Ok(addresses)
    }

    fn semantic_event_addresses_after(
        &self,
        after: Option<StableEntityId>,
        capacity: usize,
    ) -> Result<Vec<EventAddressCandidate>> {
        let fields = fields_from_schema(self.searcher.schema())?;
        let eligibility = self.semantic_eligibility_postings()?;
        let after_order = after.map(SemanticEventOrderKey::for_event).transpose()?;
        let segments = self.searcher.segment_readers();
        let inverted_indexes = segments
            .iter()
            .map(|segment| segment.inverted_index(fields.semantic_event_order))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let streams = inverted_indexes
            .iter()
            .map(|inverted| match after_order.as_ref() {
                Some(after) => inverted.terms().range().gt(after.as_bytes()).into_stream(),
                None => inverted.terms().stream(),
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut merged = TermMerger::new(streams);
        let mut candidates = Vec::with_capacity(capacity);
        while candidates.len() < capacity && merged.advance() {
            #[cfg(any(test, feature = "test-support"))]
            SEMANTIC_EVENT_ORDER_TERM_VISITS
                .set(SEMANTIC_EVENT_ORDER_TERM_VISITS.get().saturating_add(1));
            let order = SemanticEventOrderKey::decode(merged.key())?;
            let address = live_term_address(
                &merged,
                &inverted_indexes,
                segments,
                SEMANTIC_EVENT_ORDER_FIELD,
            )?;
            if let Some(address) = address {
                if eligibility.includes(address)? {
                    candidates.push(EventAddressCandidate {
                        identity_digest: order.event_digest(),
                        address,
                        source_order: None,
                    });
                }
            }
        }
        Ok(candidates)
    }

    fn semantic_eligibility_postings(&self) -> Result<&SemanticEligibilityPostings> {
        if let Some(postings) = self.semantic_eligibility_postings.get() {
            return Ok(postings);
        }
        let computed = self.semantic_policy_postings(&current_semantic_generation_policy())?;
        let _ = self.semantic_eligibility_postings.set(computed);
        self.semantic_eligibility_postings
            .get()
            .ok_or(IndexError::WriterInvariant(
                "semantic eligibility postings were not cached",
            ))
    }

    /// Selects the live documents one semantic policy admits, from indexed
    /// metadata alone.
    fn semantic_policy_postings(
        &self,
        policy: &SemanticGenerationPolicy,
    ) -> Result<SemanticEligibilityPostings> {
        let fields = fields_from_schema(self.searcher.schema())?;
        let mut total = 0_usize;
        let mut selected_segments = Vec::with_capacity(self.searcher.segment_readers().len());
        let mut role_segments = Vec::with_capacity(self.searcher.segment_readers().len());
        for segment in self.searcher.segment_readers() {
            let max_doc =
                usize::try_from(segment.max_doc()).map_err(|_| IndexError::CountOverflow)?;
            let mut class_docs = vec![false; max_doc];
            let mut discovery_eligible_docs = vec![false; max_doc];
            let mut selected_docs = vec![false; max_doc];
            visit_live_documents(
                segment,
                &Term::from_field_u64(fields.discovery_eligible, 1),
                |doc| discovery_eligible_docs[doc] = true,
            )?;
            for class in policy.candidate_event_classes {
                visit_live_documents(
                    segment,
                    &Term::from_field_text(fields.event_type, class.as_str()),
                    |doc| class_docs[doc] = true,
                )?;
            }
            for role in policy.candidate_roles {
                visit_live_documents(
                    segment,
                    &Term::from_field_text(fields.role, role.as_str()),
                    |doc| {
                        if class_docs[doc] && discovery_eligible_docs[doc] {
                            selected_docs[doc] = true;
                        }
                    },
                )?;
            }
            let mut message_docs = vec![false; max_doc];
            visit_live_documents(
                segment,
                &Term::from_field_text(fields.event_type, SourceEventClass::Message.as_str()),
                |doc| message_docs[doc] = true,
            )?;
            let mut message_roles = vec![None; max_doc];
            for role in [SourceEventRole::User, SourceEventRole::Assistant] {
                visit_live_documents(
                    segment,
                    &Term::from_field_text(fields.role, role.as_str()),
                    |doc| {
                        if message_docs[doc] {
                            message_roles[doc] = Some(role);
                        }
                    },
                )?;
            }
            total += selected_docs.iter().filter(|selected| **selected).count();
            selected_segments.push(selected_docs);
            role_segments.push(message_roles);
        }
        Ok(SemanticEligibilityPostings {
            total: u64::try_from(total).map_err(|_| IndexError::CountOverflow)?,
            segments: selected_segments,
            message_roles: role_segments,
        })
    }

    fn event_record(&self, address: DocAddress, fields: Fields) -> Result<EventRecord> {
        stored_event_record(&self.searcher, address, fields)
    }

    fn core_event_record(&self, address: DocAddress, fields: Fields) -> Result<CoreEventRecord> {
        stored_core_event_record(&self.searcher, address, fields)
    }
}

/// Visits every live document of one segment that holds `term`.
fn visit_live_documents(
    segment: &SegmentReader,
    term: &Term,
    mut visit: impl FnMut(usize),
) -> Result<()> {
    let inverted = segment.inverted_index(term.field())?;
    let Some(term_info) = inverted.get_term_info(term)? else {
        return Ok(());
    };
    let mut postings =
        inverted.read_postings_from_terminfo(&term_info, IndexRecordOption::Basic)?;
    let mut doc_id = postings.doc();
    while doc_id != TERMINATED {
        if !segment.is_deleted(doc_id) {
            visit(doc_id as usize);
        }
        doc_id = postings.advance();
    }
    Ok(())
}

/// Resolves the merged term's only live document across segments, or `None`
/// when every posting is deleted.
fn live_term_address(
    merged: &TermMerger<'_>,
    inverted_indexes: &[std::sync::Arc<InvertedIndexReader>],
    segments: &[SegmentReader],
    field: &'static str,
) -> Result<Option<DocAddress>> {
    let mut address = None;
    for (segment_ord, term_info) in merged.current_segment_ords_and_term_infos() {
        let inverted = inverted_indexes
            .get(segment_ord)
            .ok_or(IndexError::InvalidStoredDocumentField(field))?;
        let segment = segments
            .get(segment_ord)
            .ok_or(IndexError::InvalidStoredDocumentField(field))?;
        let mut postings =
            inverted.read_postings_from_terminfo(&term_info, IndexRecordOption::Basic)?;
        let mut doc_id = postings.doc();
        while doc_id != TERMINATED {
            if !segment.is_deleted(doc_id) {
                let segment_ord =
                    u32::try_from(segment_ord).map_err(|_| IndexError::CountOverflow)?;
                if address
                    .replace(DocAddress::new(segment_ord, doc_id))
                    .is_some()
                {
                    return Err(IndexError::InvalidStoredDocumentField(field));
                }
            }
            doc_id = postings.advance();
        }
    }
    Ok(address)
}

/// Pulls one globally ordered page from traversal-scoped segment streams.
///
/// `TermMerger` retains one frontier per segment between calls, so a term that
/// loses an earlier page's global cutoff is not sought and decoded again on a
/// later page. The page itself retains only `capacity` addresses.
fn session_event_address_page(
    session_id: StableEntityId,
    capacity: usize,
    merged: &mut TermMerger<'_>,
    inverted_indexes: &[std::sync::Arc<InvertedIndexReader>],
    segments: &[SegmentReader],
) -> Result<Vec<SessionEventAddressCandidate>> {
    if inverted_indexes.len() != segments.len() {
        return Err(IndexError::InvalidStoredDocumentField(
            SESSION_EVENT_ORDER_FIELD,
        ));
    }
    let mut candidates = Vec::with_capacity(capacity);
    while candidates.len() < capacity && merged.advance() {
        #[cfg(any(test, feature = "test-support"))]
        SESSION_EVENT_ORDER_TERM_VISITS
            .set(SESSION_EVENT_ORDER_TERM_VISITS.get().saturating_add(1));
        let order = SessionEventOrderKey::decode_for_session(session_id, merged.key())?;
        #[cfg(any(test, feature = "test-support"))]
        SESSION_EVENT_ORDER_VISITED_SEQUENCES
            .with(|sequences| sequences.borrow_mut().push(order.event_sequence()));
        let mut address = None;
        for (segment_ord, term_info) in merged.current_segment_ords_and_term_infos() {
            let inverted =
                inverted_indexes
                    .get(segment_ord)
                    .ok_or(IndexError::InvalidStoredDocumentField(
                        SESSION_EVENT_ORDER_FIELD,
                    ))?;
            let segment =
                segments
                    .get(segment_ord)
                    .ok_or(IndexError::InvalidStoredDocumentField(
                        SESSION_EVENT_ORDER_FIELD,
                    ))?;
            let mut postings =
                inverted.read_postings_from_terminfo(&term_info, IndexRecordOption::Basic)?;
            let mut doc_id = postings.doc();
            while doc_id != TERMINATED {
                if !segment.is_deleted(doc_id) {
                    let segment_ord =
                        u32::try_from(segment_ord).map_err(|_| IndexError::CountOverflow)?;
                    if address
                        .replace(DocAddress::new(segment_ord, doc_id))
                        .is_some()
                    {
                        return Err(IndexError::DuplicateEventIdentity(
                            order.event_id().to_string(),
                        ));
                    }
                }
                doc_id = postings.advance();
            }
        }
        if let Some(address) = address {
            candidates.push(SessionEventAddressCandidate { order, address });
        }
    }
    Ok(candidates)
}

struct SessionIdCollector {
    limit: usize,
    logical_aliases: Option<std::sync::Arc<HashMap<Uuid, StableEntityId>>>,
}

impl SessionIdCollector {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            logical_aliases: None,
        }
    }

    fn logical(limit: usize, sessions: &LogicalSessions) -> Self {
        Self {
            limit,
            logical_aliases: Some(sessions.aliases.clone()),
        }
    }
}

struct SessionIdSegmentCollector {
    high: tantivy::columnar::Column<u64>,
    low: tantivy::columnar::Column<u64>,
    limit: usize,
    logical_aliases: Option<std::sync::Arc<HashMap<Uuid, StableEntityId>>>,
    session_ids: BTreeSet<Uuid>,
    invalid: bool,
}

struct SessionIdSegmentFruit {
    session_ids: BTreeSet<Uuid>,
    invalid: bool,
}

impl Collector for SessionIdCollector {
    type Fruit = Vec<Uuid>;
    type Child = SessionIdSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        Ok(SessionIdSegmentCollector {
            high: segment.fast_fields().u64(SESSION_ID_HIGH_FIELD)?,
            low: segment.fast_fields().u64(SESSION_ID_LOW_FIELD)?,
            limit: self.limit,
            logical_aliases: self.logical_aliases.clone(),
            session_ids: BTreeSet::new(),
            invalid: false,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<SessionIdSegmentFruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut session_ids = BTreeSet::new();
        for fruit in segment_fruits {
            if fruit.invalid {
                return Err(tantivy::TantivyError::InvalidArgument(
                    "session identity fast field is absent".to_owned(),
                ));
            }
            for session_id in fruit.session_ids {
                session_ids.insert(session_id);
                if session_ids.len() > self.limit {
                    session_ids.pop_last();
                }
            }
        }
        Ok(session_ids.into_iter().collect())
    }
}

impl SegmentCollector for SessionIdSegmentCollector {
    type Fruit = SessionIdSegmentFruit;

    fn collect(&mut self, doc: DocId, _score: Score) {
        let (Some(high), Some(low)) = (self.high.first(doc), self.low.first(doc)) else {
            self.invalid = true;
            return;
        };
        let id = Uuid::from_u128((u128::from(high) << 64) | u128::from(low));
        let logical_id = self
            .logical_aliases
            .as_ref()
            .and_then(|aliases| aliases.get(&id))
            .map_or(id, |id| id.as_uuid());
        self.session_ids.insert(logical_id);
        if self.session_ids.len() > self.limit {
            self.session_ids.pop_last();
        }
    }

    fn harvest(self) -> Self::Fruit {
        SessionIdSegmentFruit {
            session_ids: self.session_ids,
            invalid: self.invalid,
        }
    }
}

pub(super) fn validate_core_event_page_budget(budget: CoreEventPageBudget) -> Result<()> {
    for (field, requested, maximum) in [
        (
            "encoded Core",
            budget.maximum_encoded_core_bytes,
            MAX_ENCODED_CORE_RECORD_BYTES,
        ),
        (
            "content",
            budget.maximum_content_bytes,
            MAX_CORE_CONTENT_BYTES,
        ),
    ] {
        if requested == 0 || requested > maximum {
            return Err(IndexError::InvalidCoreEventPageByteLimit {
                field,
                requested,
                maximum,
            });
        }
    }
    Ok(())
}

pub(super) fn core_event_page_budget_admits(
    budget: CoreEventPageBudget,
    retained_encoded_core_bytes: usize,
    retained_content_bytes: usize,
    candidate_encoded_core_bytes: usize,
    candidate_content_bytes: usize,
) -> bool {
    retained_encoded_core_bytes
        .checked_add(candidate_encoded_core_bytes)
        .is_some_and(|total| total <= budget.maximum_encoded_core_bytes)
        && retained_content_bytes
            .checked_add(candidate_content_bytes)
            .is_some_and(|total| total <= budget.maximum_content_bytes)
}

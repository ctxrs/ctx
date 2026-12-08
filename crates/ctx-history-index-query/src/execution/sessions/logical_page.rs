use super::*;
use sha2::{Digest, Sha256};

impl VerifiedIndex {
    /// Pages a logical session in merged native order. Each source advances
    /// independently; timestamps only compare the next event of each source.
    pub fn logical_session_event_page(
        &self,
        id: Uuid,
        cursor: Option<&SessionEventCursor>,
        limit: usize,
        budget: CoreEventPageBudget,
    ) -> Result<CoreSessionEventPage> {
        let logical = self.logical_sessions()?;
        let canonical = logical.canonical(id);
        let Some(members) = logical.stable_members(canonical) else {
            if cursor.is_some_and(|cursor| !cursor.member_positions.is_empty()) {
                return Err(IndexError::InvalidSessionEventCursorCoordinate);
            }
            return self.core_session_event_page_with_budget(id, cursor, limit, budget);
        };
        // A cursor issued before logical sessions names one authenticated
        // physical stream. Keep that ordering for the life of the cursor.
        if let Some(cursor) = cursor.filter(|cursor| cursor.member_positions.is_empty()) {
            let physical = cursor.session_id.as_uuid();
            self.validate_session_event_cursor_request(physical, cursor)?;
            if !members.contains(&cursor.session_id) {
                return Err(IndexError::SessionEventCursorSessionMismatch);
            }
            return self.core_session_event_page_with_budget(physical, Some(cursor), limit, budget);
        }
        if members.len() == 1 && members[0].as_uuid() == canonical {
            return self.core_session_event_page_with_budget(canonical, cursor, limit, budget);
        }
        if !(1..=MAX_SESSION_EVENT_PAGE_ITEMS).contains(&limit) {
            return Err(IndexError::InvalidSessionEventPageSize {
                requested: limit,
                maximum: MAX_SESSION_EVENT_PAGE_ITEMS,
            });
        }
        validate_core_event_page_budget(budget)?;
        let member_set_digest = member_set_digest(&members)?;
        let session_id = logical.full_id(members[0]);
        let fields = fields_from_schema(self.searcher.schema())?;
        let mut positions = if let Some(cursor) = cursor {
            self.validate_session_event_cursor_request(canonical, cursor)?;
            let cursor_positions = cursor.member_positions.to_map();
            if cursor.member_set_digest != Some(member_set_digest)
                || cursor.session_id != session_id
                || !cursor_positions
                    .values()
                    .any(|after| *after == cursor.after)
                || cursor_positions
                    .keys()
                    .any(|id| !members.iter().any(|member| member.as_uuid() == *id))
            {
                return Err(IndexError::InvalidSessionEventCursorCoordinate);
            }
            cursor_positions
        } else {
            BTreeMap::new()
        };

        let mut streams = members
            .iter()
            .map(|&member| {
                let after = positions
                    .get(&member.as_uuid())
                    .map(|after| {
                        let physical = SessionEventCursor::new(&self.generation_id, member, *after);
                        self.validate_session_event_cursor(member, &physical, fields)
                    })
                    .transpose()?;
                Ok(SessionEventStream {
                    member,
                    after,
                    candidate: self
                        .session_event_addresses_after(member, after, 1, fields)?
                        .into_iter()
                        .next(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut items = Vec::new();
        let mut item_cursors = Vec::new();
        let mut cursor_positions = cursor
            .map(|cursor| cursor.member_positions.clone())
            .unwrap_or_default();
        let mut encoded_core_bytes = 0_usize;
        let mut content_bytes = 0_usize;
        let terminal = loop {
            let Some((stream, _)) = streams
                .iter_mut()
                .enumerate()
                .filter_map(|(stream, state)| {
                    let time = state.candidate?.order.occurred_at_unix_ms();
                    Some((stream, (time.is_none(), time, stream)))
                })
                .min_by_key(|(_, order)| *order)
            else {
                break true;
            };
            if items.len() == limit {
                break false;
            }
            let candidate = streams[stream]
                .candidate
                .expect("selected a nonempty stream");
            let (record, encoded) =
                stored_core_event_record_with_size(&self.searcher, candidate.address, fields)?;
            let content = core_content_bytes(&record.core_record.content)?;
            if SessionEventOrderKey::for_core_record(&record.core_record)? != candidate.order
                || record.session_id != members[stream]
            {
                return Err(IndexError::InvalidStoredDocumentField(
                    SESSION_EVENT_ORDER_FIELD,
                ));
            }
            if !items.is_empty()
                && !core_event_page_budget_admits(
                    budget,
                    encoded_core_bytes,
                    content_bytes,
                    encoded,
                    content,
                )
            {
                break false;
            }
            encoded_core_bytes = encoded_core_bytes
                .checked_add(encoded)
                .ok_or(IndexError::CountOverflow)?;
            content_bytes = content_bytes
                .checked_add(content)
                .ok_or(IndexError::CountOverflow)?;
            let after = session_event_coordinate(candidate.order);
            positions.insert(members[stream].as_uuid(), after);
            cursor_positions = cursor_positions.with_update(members[stream].as_uuid(), after);
            let mut cursor = SessionEventCursor::new(&self.generation_id, session_id, after);
            cursor.member_set_digest = Some(member_set_digest);
            cursor.member_positions = cursor_positions.clone();
            item_cursors.push(cursor);
            items.push(record);
            streams[stream].after = Some(candidate.order);
            streams[stream].candidate = self
                .session_event_addresses_after(
                    streams[stream].member,
                    streams[stream].after,
                    1,
                    fields,
                )?
                .into_iter()
                .next();
        };

        Ok(CoreSessionEventPage {
            generation_id: self.generation_id.clone(),
            session_id,
            items,
            next_cursor: (!terminal).then(|| item_cursors.last().cloned()).flatten(),
            item_cursors,
            encoded_core_bytes,
            content_bytes,
            terminal,
        })
    }
}

struct SessionEventStream {
    member: StableEntityId,
    after: Option<SessionEventOrderKey>,
    candidate: Option<SessionEventAddressCandidate>,
}

fn member_set_digest(members: &[StableEntityId]) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    digest.update(b"ctx-session-member-set-v1\0");
    digest.update((members.len() as u64).to_be_bytes());
    for member in members {
        digest.update(member.encode_canonical()?);
    }
    Ok(digest.finalize().into())
}

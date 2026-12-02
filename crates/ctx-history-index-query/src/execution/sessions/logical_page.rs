use super::*;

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
        let session_id = logical.full_id(members[0]);
        let fields = fields_from_schema(self.searcher.schema())?;
        let mut positions = if let Some(cursor) = cursor {
            self.validate_session_event_cursor_request(canonical, cursor)?;
            if cursor.session_id != session_id
                || !cursor
                    .member_positions
                    .values()
                    .any(|after| *after == cursor.after)
                || cursor
                    .member_positions
                    .keys()
                    .any(|id| !members.iter().any(|member| member.as_uuid() == *id))
            {
                return Err(IndexError::InvalidSessionEventCursorCoordinate);
            }
            cursor.member_positions.clone()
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
                Ok(self
                    .session_event_addresses_after(member, after, limit + 1, fields)?
                    .into_iter()
                    .peekable())
            })
            .collect::<Result<Vec<_>>>()?;
        let mut items = Vec::new();
        let mut item_cursors = Vec::new();
        let mut encoded_core_bytes = 0_usize;
        let mut content_bytes = 0_usize;
        let terminal = loop {
            let Some((stream, _)) = streams
                .iter_mut()
                .enumerate()
                .filter_map(|(stream, records)| {
                    let time = records.peek()?.order.occurred_at_unix_ms();
                    Some((stream, (time.is_none(), time, stream)))
                })
                .min_by_key(|(_, order)| *order)
            else {
                break true;
            };
            if items.len() == limit {
                break false;
            }
            let candidate = streams[stream].next().expect("selected a nonempty stream");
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
            let mut cursor = SessionEventCursor::new(&self.generation_id, session_id, after);
            cursor.member_positions.clone_from(&positions);
            item_cursors.push(cursor);
            items.push(record);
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

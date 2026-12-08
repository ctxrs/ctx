use super::*;
use crate::filtering::fold_metadata_case;

impl CoreEventRangeSelection {
    pub fn new<I, S>(
        since_unix_ms: i64,
        until_unix_ms: i64,
        providers: I,
    ) -> CoreEventRangeResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::with_filters(
            since_unix_ms,
            until_unix_ms,
            CoreEventRangeFilters {
                providers: providers.into_iter().map(Into::into).collect(),
                ..CoreEventRangeFilters::default()
            },
        )
    }

    pub fn with_filters(
        since_unix_ms: i64,
        until_unix_ms: i64,
        filters: CoreEventRangeFilters,
    ) -> CoreEventRangeResult<Self> {
        if since_unix_ms >= until_unix_ms {
            return Err(CoreEventRangeError::InvalidRange {
                since_unix_ms,
                until_unix_ms,
            });
        }
        Self::for_domain(
            CoreEventRangeDomain::Timestamped {
                since_unix_ms,
                until_unix_ms,
            },
            filters,
        )
    }

    pub fn all(filters: CoreEventRangeFilters) -> CoreEventRangeResult<Self> {
        Self::for_domain(CoreEventRangeDomain::All, filters)
    }

    fn for_domain(
        domain: CoreEventRangeDomain,
        mut filters: CoreEventRangeFilters,
    ) -> CoreEventRangeResult<Self> {
        canonicalize_providers(&mut filters.providers)?;
        canonicalize_optional_filter("history_source", &mut filters.history_source, false)?;
        canonicalize_optional_filter("provider_key", &mut filters.provider_key, false)?;
        canonicalize_optional_filter("source_id", &mut filters.source_id, false)?;
        canonicalize_optional_filter("source_format", &mut filters.source_format, false)?;
        canonicalize_optional_filter(
            "provider_session_id",
            &mut filters.provider_session_id,
            false,
        )?;
        canonicalize_optional_filter("branch", &mut filters.branch, false)?;
        canonicalize_optional_filter("workspace", &mut filters.workspace, true)?;
        canonicalize_optional_filter("event_type", &mut filters.event_type, false)?;
        canonicalize_optional_filter("role", &mut filters.role, false)?;
        canonicalize_optional_filter("file", &mut filters.file, true)?;
        let history_source_parts = filters
            .history_source
            .as_deref()
            .map(parse_history_source)
            .transpose()?;
        let digest = selection_digest(domain, &filters, &[]);
        Ok(Self {
            domain,
            filters,
            history_source_parts,
            physical_session_ids: Vec::new(),
            digest,
        })
    }

    /// Bind a session selector to the physical members of this logical
    /// session. Continuations remain bound to the original selector and pin.
    pub fn bind_logical_session(&mut self, index: &VerifiedIndex) -> Result<()> {
        self.bind_logical_session_for_cursor(index, None)
    }

    /// Bind a logical session while preserving the physical selector used by
    /// pre-2.7 cursors. New cursors carry the resolved member set in their
    /// selection digest, so an old cursor can never silently resume a merged
    /// stream.
    pub fn bind_logical_session_for_cursor(
        &mut self,
        index: &VerifiedIndex,
        cursor: Option<&CoreEventRangeCursor>,
    ) -> Result<()> {
        if !self.physical_session_ids.is_empty() {
            return Ok(());
        }
        if let Some(id) = self.filters.session_id {
            let members = index.logical_session_members(id)?;
            if members.as_slice() != [id] {
                let legacy_digest = self.digest;
                if cursor.is_some_and(|cursor| cursor.selection_digest() == legacy_digest) {
                    self.physical_session_ids = vec![id];
                    return Ok(());
                }
                self.physical_session_ids = members;
                self.digest =
                    selection_digest(self.domain, &self.filters, &self.physical_session_ids);
            }
        }
        Ok(())
    }

    fn excludes_session(&self, id: Uuid) -> bool {
        if self.physical_session_ids.is_empty() {
            self.filters
                .session_id
                .is_some_and(|expected| id != expected)
        } else {
            !self.physical_session_ids.contains(&id)
        }
    }

    pub fn domain(&self) -> CoreEventRangeDomain {
        self.domain
    }

    pub fn since_unix_ms(&self) -> Option<i64> {
        match self.domain {
            CoreEventRangeDomain::All => None,
            CoreEventRangeDomain::Timestamped { since_unix_ms, .. } => Some(since_unix_ms),
        }
    }

    pub fn until_unix_ms(&self) -> Option<i64> {
        match self.domain {
            CoreEventRangeDomain::All => None,
            CoreEventRangeDomain::Timestamped { until_unix_ms, .. } => Some(until_unix_ms),
        }
    }

    pub fn filters(&self) -> &CoreEventRangeFilters {
        &self.filters
    }

    /// Stored workspace evidence and whether each value matches this selection's
    /// indexed workspace predicate. With no workspace filter, every value matches.
    pub fn workspace_metadata<'a>(
        &'a self,
        record: &'a CoreRecord,
    ) -> impl Iterator<Item = (&'a str, bool)> + 'a {
        record
            .content
            .activity
            .iter()
            .flat_map(|activity| &activity.facts)
            .filter(|fact| {
                matches!(
                    fact.kind,
                    LiteralFactKind::Workspace
                        | LiteralFactKind::SessionCwd
                        | LiteralFactKind::ToolWorkdir
                        | LiteralFactKind::Project
                )
            })
            .map(|fact| {
                (
                    fact.value.as_str(),
                    self.filters
                        .workspace
                        .as_deref()
                        .is_none_or(|expected| fold_metadata_case(&fact.value).contains(expected)),
                )
            })
    }

    pub fn cursor_for(
        &self,
        generation_id: &str,
        event: &CoreEventRecord,
    ) -> CoreEventRangeResult<CoreEventRangeCursor> {
        #[cfg(any(test, feature = "test-support"))]
        EVENT_RANGE_CURSOR_RECORD_RESERIALIZATIONS.set(
            EVENT_RANGE_CURSOR_RECORD_RESERIALIZATIONS
                .get()
                .saturating_add(1),
        );
        let encoded_core_bytes = event
            .core_record
            .encode_stored()
            .map_err(IndexError::from)?
            .len();
        let content_bytes = core_content_bytes(&event.core_record.content)?;
        let order = EventRangeOrderKey::for_core_record(
            &event.core_record,
            encoded_core_bytes,
            content_bytes,
        )?;
        if !self.accepts_order(order) || !self.accepts_record(event) {
            return Err(CoreEventRangeError::InvalidCursorCoordinate);
        }
        CoreEventRangeCursor::new(generation_id, self.digest, order)
    }

    pub(super) fn accepts_order(&self, order: EventRangeOrderKey) -> bool {
        match self.domain {
            CoreEventRangeDomain::All => true,
            CoreEventRangeDomain::Timestamped {
                since_unix_ms,
                until_unix_ms,
            } => order
                .occurred_at_unix_ms()
                .is_some_and(|timestamp| (since_unix_ms..until_unix_ms).contains(&timestamp)),
        }
    }

    pub(super) fn accepts_record(&self, event: &CoreEventRecord) -> bool {
        let filters = &self.filters;
        let record = &event.core_record;
        if !filters.providers.is_empty()
            && filters
                .providers
                .binary_search_by(|candidate| candidate.as_str().cmp(&event.provider))
                .is_err()
        {
            return false;
        }
        if filters
            .source_identity
            .is_some_and(|expected| record.source.identity().as_uuid() != expected)
            || filters
                .source_format
                .as_deref()
                .is_some_and(|expected| event.source_format != expected)
            || filters
                .provider_session_id
                .as_deref()
                .is_some_and(|expected| event.provider_session_id.as_deref() != Some(expected))
            || self.excludes_session(event.session_id.as_uuid())
            || filters.parent_session_id.is_some_and(|expected| {
                event.parent_session_id.map(|id| id.as_uuid()) != Some(expected)
            })
            || filters.root_session_id.is_some_and(|expected| {
                event.root_session_id.map(|id| id.as_uuid()) != Some(expected)
            })
            || filters.branch.as_deref().is_some_and(|expected| {
                !has_literal_fact(record, LiteralFactKind::Branch, |value| value == expected)
            })
            || filters
                .event_type
                .as_deref()
                .is_some_and(|expected| event.event_type != expected)
            || filters
                .role
                .as_deref()
                .is_some_and(|expected| event.role.as_deref() != Some(expected))
        {
            return false;
        }
        if (filters.scope == CoreEventRangeScope::Primary
            && event.agent_scope != Some(CoreAgentScope::Primary))
            || (filters.scope == CoreEventRangeScope::Subagent
                && event.agent_scope != Some(CoreAgentScope::Subagent))
        {
            return false;
        }
        if filters.workspace.is_some()
            && !self.workspace_metadata(record).any(|(_, matches)| matches)
        {
            return false;
        }
        if filters.file.as_deref().is_some_and(|expected| {
            !has_literal_fact(record, LiteralFactKind::File, |value| {
                fold_metadata_case(value).contains(expected)
            })
        }) {
            return false;
        }
        if filters.provider_key.is_some()
            || filters.source_id.is_some()
            || self.history_source_parts.is_some()
        {
            let Some((provider_key, source_id)) = custom_source_identity(&event.event) else {
                return false;
            };
            if filters
                .provider_key
                .as_deref()
                .is_some_and(|expected| provider_key != expected)
                || filters
                    .source_id
                    .as_deref()
                    .is_some_and(|expected| source_id != expected)
                || self.history_source_parts.as_ref().is_some_and(
                    |(expected_provider, expected_source)| {
                        provider_key != expected_provider || source_id != expected_source
                    },
                )
            {
                return false;
            }
        }
        true
    }
}

fn canonicalize_providers(providers: &mut Vec<String>) -> CoreEventRangeResult<()> {
    for provider in providers.iter_mut() {
        *provider = provider.trim().to_owned();
        if provider.is_empty() || provider.len() > MAX_PROVIDER_FILTER_BYTES {
            return Err(CoreEventRangeError::InvalidFilter { field: "provider" });
        }
    }
    providers.sort_unstable();
    providers.dedup();
    if providers.len() > MAX_EVENT_RANGE_PROVIDERS {
        return Err(CoreEventRangeError::InvalidFilter { field: "provider" });
    }
    Ok(())
}

fn canonicalize_optional_filter(
    field: &'static str,
    value: &mut Option<String>,
    lowercase: bool,
) -> CoreEventRangeResult<()> {
    let Some(current) = value.take() else {
        return Ok(());
    };
    let mut current = current.trim().to_owned();
    if current.is_empty() || current.len() > MAX_DOCUMENT_METADATA_BYTES {
        return Err(CoreEventRangeError::InvalidFilter { field });
    }
    if lowercase {
        current = fold_metadata_case(&current);
    }
    *value = Some(current);
    Ok(())
}

fn parse_history_source(value: &str) -> CoreEventRangeResult<(String, String)> {
    let Some((provider, source)) = value.split_once('/') else {
        return Err(CoreEventRangeError::InvalidFilter {
            field: "history_source",
        });
    };
    if provider.is_empty() || source.is_empty() {
        return Err(CoreEventRangeError::InvalidFilter {
            field: "history_source",
        });
    }
    Ok((provider.to_owned(), source.to_owned()))
}

fn selection_digest(
    domain: CoreEventRangeDomain,
    filters: &CoreEventRangeFilters,
    physical_session_ids: &[Uuid],
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(SELECTION_DOMAIN);
    match domain {
        CoreEventRangeDomain::All => digest.update([0]),
        CoreEventRangeDomain::Timestamped {
            since_unix_ms,
            until_unix_ms,
        } => {
            digest.update([1]);
            digest.update(since_unix_ms.to_be_bytes());
            digest.update(until_unix_ms.to_be_bytes());
        }
    }
    digest_strings(&mut digest, &filters.providers);
    let source_identity = filters.source_identity.map(|value| value.to_string());
    let session_id = filters.session_id.map(|value| value.to_string());
    let parent_session_id = filters.parent_session_id.map(|value| value.to_string());
    let root_session_id = filters.root_session_id.map(|value| value.to_string());
    digest_option(&mut digest, source_identity.as_deref());
    for value in [
        filters.history_source.as_deref(),
        filters.provider_key.as_deref(),
        filters.source_id.as_deref(),
        filters.source_format.as_deref(),
        filters.provider_session_id.as_deref(),
        session_id.as_deref(),
        parent_session_id.as_deref(),
        root_session_id.as_deref(),
        filters.branch.as_deref(),
        filters.workspace.as_deref(),
        filters.event_type.as_deref(),
        filters.role.as_deref(),
        filters.file.as_deref(),
    ] {
        digest_option(&mut digest, value);
    }
    digest.update([match filters.scope {
        CoreEventRangeScope::All => 0,
        CoreEventRangeScope::Primary => 1,
        CoreEventRangeScope::Subagent => 2,
    }]);
    digest.update([match filters.direction {
        CoreEventRangeDirection::Ascending => 0,
        CoreEventRangeDirection::Descending => 1,
    }]);
    if !physical_session_ids.is_empty() {
        digest.update((physical_session_ids.len() as u64).to_be_bytes());
        for id in physical_session_ids {
            digest.update(id.as_bytes());
        }
    }
    digest.finalize().into()
}

fn has_literal_fact(
    record: &CoreRecord,
    kind: LiteralFactKind,
    mut matches: impl FnMut(&str) -> bool,
) -> bool {
    record
        .content
        .activity
        .as_ref()
        .into_iter()
        .flat_map(|activity| &activity.facts)
        .any(|fact| fact.kind == kind && matches(&fact.value))
}

fn digest_strings(digest: &mut Sha256, values: &[String]) {
    digest.update((values.len() as u64).to_be_bytes());
    for value in values {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
}

fn digest_option(digest: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            digest.update([1]);
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value.as_bytes());
        }
        None => digest.update([0]),
    }
}

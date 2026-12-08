use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use ctx_history_core::codex_session::{
    codex_logical_session_id, CODEX_PROMPT_HISTORY_FORMAT, CODEX_REVERT_ROLLOUT_ANCHOR,
    CODEX_ROLLOUT_FORMAT,
};
use ctx_history_core::SourceAnchor;

use super::*;

/// A verified archive adapter may associate an indexed source with the original
/// logical session mapped into the same destination binding as its records.
pub type ArchiveLogicalSessions = BTreeMap<[u8; 32], (StableEntityId, bool)>;
pub(crate) type ArchiveSessionAliases = BTreeMap<[u8; 32], (StableEntityId, StableEntityId)>;

#[derive(Default)]
pub(crate) struct LogicalSessions {
    pub(super) aliases: Arc<HashMap<Uuid, StableEntityId>>,
    groups: BTreeMap<Uuid, Vec<SessionMember>>,
}

struct SessionMember {
    id: StableEntityId,
    preferred: bool,
}

impl LogicalSessions {
    pub(super) fn canonical(&self, id: Uuid) -> Uuid {
        self.aliases.get(&id).map_or(id, |id| id.as_uuid())
    }

    pub(super) fn full_id(&self, id: StableEntityId) -> StableEntityId {
        self.aliases.get(&id.as_uuid()).copied().unwrap_or(id)
    }

    pub(super) fn preferred(&self, id: Uuid) -> Uuid {
        self.groups
            .get(&self.canonical(id))
            .and_then(|members| members.first())
            .map_or(id, |member| member.id.as_uuid())
    }

    pub(super) fn members(&self, id: Uuid) -> Vec<Uuid> {
        self.groups.get(&self.canonical(id)).map_or_else(
            || vec![id],
            |members| members.iter().map(|member| member.id.as_uuid()).collect(),
        )
    }

    pub(super) fn stable_members(&self, id: Uuid) -> Option<Vec<StableEntityId>> {
        Some(
            self.groups
                .get(&self.canonical(id))?
                .iter()
                .map(|member| member.id)
                .collect(),
        )
    }

    pub(super) fn matching_prefix(&self, prefix: &str) -> impl Iterator<Item = Uuid> + '_ {
        let prefix = prefix.to_owned();
        let lower_bound = Uuid::parse_str(&format!("{:0<32}", prefix.replace('-', "")))
            .expect("validated UUID prefix");
        self.groups
            .range(lower_bound..)
            .map(|(id, _)| *id)
            .take_while(move |id| id.to_string().starts_with(&prefix))
    }

    pub(super) fn removed_session_rows(&self) -> usize {
        self.groups.values().map(|members| members.len() - 1).sum()
    }
}

impl VerifiedIndex {
    pub fn set_archive_logical_sessions(&mut self, archives: ArchiveLogicalSessions) {
        self.archive_logical_sessions = archives;
        self.logical_sessions.take();
    }

    pub fn set_archive_session_aliases(&mut self, aliases: ArchiveSessionAliases) {
        self.archive_session_aliases = aliases;
        self.logical_sessions.take();
    }

    pub fn logical_session_id(&self, id: StableEntityId) -> Result<StableEntityId> {
        Ok(self.logical_sessions()?.full_id(id))
    }

    /// Project a read result after the physical record has been verified.
    pub fn project_logical_event_session(&self, event: &mut EventRecord) -> Result<()> {
        let logical = self.logical_sessions()?;
        event.session_id = logical.full_id(event.session_id);
        event.parent_session_id = event.parent_session_id.map(|id| logical.full_id(id));
        event.root_session_id = event.root_session_id.map(|id| logical.full_id(id));
        Ok(())
    }

    pub fn logical_session_members(&self, id: Uuid) -> Result<Vec<Uuid>> {
        Ok(self.logical_sessions()?.members(id))
    }

    pub(super) fn logical_sessions(&self) -> Result<&LogicalSessions> {
        if let Some(sessions) = self.logical_sessions.get() {
            return Ok(sessions);
        }
        let sessions = self.read_logical_sessions()?;
        Ok(self.logical_sessions.get_or_init(|| sessions))
    }

    fn read_logical_sessions(&self) -> Result<LogicalSessions> {
        let mut logical = LogicalSessions::default();
        let has_prompts = self.has_source_format(CODEX_PROMPT_HISTORY_FORMAT)?;
        let has_rollouts = self.has_source_format(CODEX_ROLLOUT_FORMAT)?;
        if !has_prompts && !has_rollouts && self.archive_logical_sessions.is_empty() {
            return Ok(logical);
        }

        let fields = fields_from_schema(self.searcher.schema())?;
        let mut terms = Vec::new();
        if has_prompts {
            terms.push(Term::from_field_text(
                fields.source_format,
                CODEX_PROMPT_HISTORY_FORMAT,
            ));
        }
        // Reverted rollouts have distinct physical IDs even in a root with
        // no prompt history. Ordinary rollouts already carry the canonical ID.
        if has_rollouts {
            if let Some(tokens) = self.codex_revert_rollout_source_tokens() {
                terms.extend(
                    tokens
                        .iter()
                        .map(|token| Term::from_field_text(fields.source_key, token)),
                );
            } else {
                terms.extend(
                    self.try_manifest()?
                        .sources
                        .iter()
                        .filter_map(|certificate| {
                            let source = certificate.observation().source();
                            (source.provider() == "codex"
                                && source.source_format() == CODEX_ROLLOUT_FORMAT
                                && matches!(
                                    source.anchor(),
                                    SourceAnchor::ProviderNative { namespace, .. }
                                        if namespace == CODEX_REVERT_ROLLOUT_ANCHOR
                                ))
                            .then(|| {
                                Term::from_field_text(
                                    fields.source_key,
                                    &ctx_history_index_format::source_token(source),
                                )
                            })
                        }),
                );
            }
        }
        terms.extend(
            self.archive_logical_sessions
                .keys()
                .map(|source| Term::from_field_text(fields.source_key, &hex(source))),
        );
        if terms.is_empty() {
            return Ok(logical);
        }
        let query = TermSetQuery::new(terms);
        let mut aliases = HashMap::new();
        for event in self.session_anchors(&query, fields)? {
            let native_id = event.provider_session_id.as_deref();
            let claim = if event.source_format == "ctx_archive_v1" {
                self.archive_logical_sessions
                    .get(&event.source.identity().digest())
                    .copied()
            } else if let Some(native_id) = native_id {
                codex_logical_session_id(&event.source, native_id)?
                    .map(|id| (id, event.source_format == CODEX_ROLLOUT_FORMAT))
            } else {
                None
            };
            let Some((canonical, preferred)) = claim else {
                continue;
            };
            aliases.insert(event.session_id.as_uuid(), canonical);
            aliases.insert(canonical.as_uuid(), canonical);
            logical
                .groups
                .entry(canonical.as_uuid())
                .or_default()
                .push(SessionMember {
                    id: event.session_id,
                    preferred,
                });
        }
        for &(alias, canonical) in self.archive_session_aliases.values() {
            aliases.insert(alias.as_uuid(), canonical);
            aliases.insert(canonical.as_uuid(), canonical);
        }
        // A regular rollout already has the canonical ID. Probe just the
        // sessions referenced by prompts or revisions without decoding
        // unrelated rollouts.
        if has_rollouts && !logical.groups.is_empty() {
            let query = TermSetQuery::new(
                logical
                    .groups
                    .keys()
                    .map(|id| Term::from_field_text(fields.session_id, &id.to_string())),
            );
            for id in self.physical_session_ids(&query)? {
                let members = logical
                    .groups
                    .get_mut(&id)
                    .expect("selected a logical group");
                if !members.iter().any(|member| member.id.as_uuid() == id) {
                    members.push(SessionMember {
                        id: aliases[&id],
                        preferred: true,
                    });
                }
            }
        }
        for (canonical, members) in &mut logical.groups {
            members.sort_unstable_by_key(|member| {
                (
                    member.id.as_uuid() != *canonical,
                    !member.preferred,
                    member.id.as_uuid(),
                )
            });
        }
        logical.aliases = Arc::new(aliases);
        Ok(logical)
    }
}

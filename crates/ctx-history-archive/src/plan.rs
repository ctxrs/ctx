//! Complete event selection and whole-conversation scope on one pinned reader.

pub mod summary;

use crate::{
    hex, invalid, ArchiveIdentity, ExportReceipt, Result, Selection, SessionMember, SourceKey,
    StableEntityId, VerifiedIndex,
};
use ctx_history_index::{
    CoreEventRangeDomain, CoreEventRangeFilters, CoreEventRangeSelection,
    DEFAULT_CORE_EVENT_PAGE_BUDGET,
};
use rusqlite::{params, Connection};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use summary::{ConversationPreview, ExportPreview, ScopeCounts};

const PAGE_SIZE: usize = 64;
pub const DEFAULT_PREVIEW_LIMIT: usize = 100;
pub const MAX_PREVIEW_LIMIT: usize = 1000;

pub struct ExportPlan {
    root: PathBuf,
    index: VerifiedIndex,
    explicit: Selection,
    filtered: bool,
    db: Connection,
    preview: ExportPreview,
}

impl ExportPlan {
    pub fn preview(&self) -> &ExportPreview {
        &self.preview
    }

    /// Publication uses the same immutable generation and exact resolved set.
    pub fn export(&self, destination: &Path) -> Result<ExportReceipt> {
        if self.preview.selected_conversations == 0 {
            return Err(invalid("no matching conversations; no archive created"));
        }
        crate::retained::export_pinned(
            &self.root,
            &self.index,
            destination,
            self.preview.identity.clone(),
            &crate::selection::SessionSelection {
                explicit: &self.explicit,
                resolved: Some(&self.db),
                filtered: self.filtered,
            },
        )
    }
}

pub fn plan_export(
    root: &Path,
    identity: ArchiveIdentity,
    explicit: &Selection,
    query: &CoreEventRangeSelection,
) -> Result<ExportPlan> {
    plan_export_with_pagination(root, identity, explicit, query, DEFAULT_PREVIEW_LIMIT, None)
}

pub fn plan_export_with_pagination(
    root: &Path,
    identity: ArchiveIdentity,
    explicit: &Selection,
    query: &CoreEventRangeSelection,
    limit: usize,
    after: Option<&str>,
) -> Result<ExportPlan> {
    plan_export_with_control_and_pagination(
        root,
        identity,
        explicit,
        query,
        limit,
        after,
        || Ok(()),
    )
}

/// Any interrupted traversal fails without returning a partial selection.
pub fn plan_export_with_control(
    root: &Path,
    identity: ArchiveIdentity,
    explicit: &Selection,
    query: &CoreEventRangeSelection,
    control: impl FnMut() -> Result<()>,
) -> Result<ExportPlan> {
    plan_export_with_control_and_pagination(
        root,
        identity,
        explicit,
        query,
        DEFAULT_PREVIEW_LIMIT,
        None,
        control,
    )
}

pub fn plan_export_with_control_and_pagination(
    root: &Path,
    identity: ArchiveIdentity,
    explicit: &Selection,
    query: &CoreEventRangeSelection,
    limit: usize,
    after: Option<&str>,
    mut control: impl FnMut() -> Result<()>,
) -> Result<ExportPlan> {
    if !(1..=MAX_PREVIEW_LIMIT).contains(&limit) {
        return Err(invalid("--limit must be between 1 and 1000"));
    }
    if let Some(after) = after {
        if !crate::is_digest(after) {
            return Err(invalid(
                "--after expects a full 64-character lowercase Core session digest",
            ));
        }
    }
    identity.validate()?;
    explicit.validate()?;
    control()?;
    let index = VerifiedIndex::open_pinned(root.join("search/lexical"))?;
    let origins = original_identities(root, &index)?;
    let archive_owned = crate::is_archive_root(root)?;
    let member_bytes = original_member_bytes(root, &index, archive_owned)?;
    let identities: BTreeSet<_> = origins
        .values()
        .map(|i| (i.origin.clone(), i.view.clone()))
        .collect();
    if !identities.is_empty()
        && !identities.contains(&(identity.origin.clone(), identity.view.clone()))
    {
        return Err(invalid("--origin and --view must select an original identity retained in this archive-owned root; restored history cannot be relabeled"));
    }
    let excluded_identities = identities
        .into_iter()
        .filter(|(origin, view)| origin != &identity.origin || view != &identity.view)
        .map(|(origin, view)| ArchiveIdentity { origin, view })
        .collect();
    // SQLite's temporary database uses OS delete-on-close semantics, including
    // abrupt process termination. Its bounded cache can still spill to disk.
    let db = Connection::open("")?;
    db.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048;
        CREATE TABLE selected_sessions(id TEXT PRIMARY KEY, source TEXT NOT NULL, stable TEXT NOT NULL, matches INTEGER NOT NULL);
        CREATE INDEX selected_sources ON selected_sessions(source); BEGIN;")?;
    let mut cursor = None;
    loop {
        control()?;
        let page = index.core_event_range_page_with_budget(
            query,
            cursor.as_ref(),
            PAGE_SIZE,
            DEFAULT_CORE_EVENT_PAGE_BUDGET,
        )?;
        for event in page.items {
            control()?;
            let record = &event.core_record;
            if !explicit.includes_source(&record.source)
                || !explicit.includes_session(record.session_id)
                || origins
                    .get(&record.source.identity().digest())
                    .is_some_and(|origin| origin != &identity)
            {
                continue;
            }
            db.execute(
                "INSERT INTO selected_sessions VALUES (?1,?2,?3,1)
                ON CONFLICT(id) DO UPDATE SET matches=matches+1",
                params![
                    hex(&record.session_id.digest()),
                    hex(&record.source.identity().digest()),
                    serde_json::to_string(&record.session_id)?
                ],
            )?;
        }
        if page.terminal {
            break;
        }
        cursor = Some(
            page.next_cursor
                .ok_or_else(|| invalid("incomplete event selection: no continuation cursor"))?,
        );
    }
    db.execute_batch("COMMIT")?;
    let mut preview = ExportPreview {
        generation_id: index.generation_id().to_owned(),
        identity,
        excluded_identities,
        workspace: query.filters().workspace.clone(),
        since_unix_ms: query.since_unix_ms(),
        until_unix_ms: query.until_unix_ms(),
        selection_complete: true,
        selected_conversations: 0,
        member_bytes: 0,
        scope: ScopeCounts::default(),
        conversations: Vec::new(),
        conversations_truncated: false,
        next_after: None,
        preview_limit: limit,
        preview_after: after.map(str::to_owned),
    };
    let mut all_conversations = Vec::new();
    let mut aggregate_members = BTreeSet::<(String, String)>::new();
    {
        let mut sessions =
            db.prepare("SELECT stable,matches FROM selected_sessions ORDER BY id")?;
        let mut rows = sessions.query([])?;
        while let Some(row) = rows.next()? {
            control()?;
            let session: StableEntityId = serde_json::from_str(&row.get::<_, String>(0)?)?;
            let mut conversation = ConversationPreview::new(session, row.get(1)?);
            let indexed_session_digest = session.digest();
            let mut cursor = None;
            loop {
                control()?;
                let page = index.core_session_event_page_with_budget(
                    session.as_uuid(),
                    cursor.as_ref(),
                    PAGE_SIZE,
                    DEFAULT_CORE_EVENT_PAGE_BUDGET,
                )?;
                for event in page.items {
                    control()?;
                    conversation.member_bytes = conversation
                        .member_bytes
                        .checked_add(event.core_record.encode_stored()?.len() as u64 + 1)
                        .ok_or_else(|| invalid("member byte count overflow"))?;
                    conversation.observe(&event, query);
                }
                if page.terminal {
                    break;
                }
                cursor = Some(page.next_cursor.ok_or_else(|| {
                    invalid("incomplete conversation scope: no continuation cursor")
                })?);
            }
            preview.selected_conversations += 1;
            preview.scope.add(&conversation.scope);
            if archive_owned {
                let member = member_bytes
                    .get(&(
                        conversation.core_source_digest.clone(),
                        indexed_session_digest,
                    ))
                    .ok_or_else(|| {
                        invalid(
                        "committed archive member metadata is missing for selected conversation",
                    )
                    })?;
                conversation.member_bytes = member.bytes;
                if aggregate_members.insert((member.path.clone(), member.sha256.clone())) {
                    preview.member_bytes = preview
                        .member_bytes
                        .checked_add(member.bytes)
                        .ok_or_else(|| invalid("member byte count overflow"))?;
                }
            } else {
                preview.member_bytes = preview
                    .member_bytes
                    .checked_add(conversation.member_bytes)
                    .ok_or_else(|| invalid("member byte count overflow"))?;
            }
            all_conversations.push(conversation);
        }
    }
    let start = after
        .map(|cursor| {
            all_conversations
                .iter()
                .position(|conversation| conversation.core_session_digest.as_str() > cursor)
                .unwrap_or(all_conversations.len())
        })
        .unwrap_or(0);
    let end = start.saturating_add(limit).min(all_conversations.len());
    preview.conversations = all_conversations[start..end].to_vec();
    preview.conversations_truncated = end < all_conversations.len();
    preview.next_after = preview
        .conversations_truncated
        .then(|| {
            preview
                .conversations
                .last()
                .map(|conversation| conversation.core_session_digest.clone())
        })
        .flatten();
    control()?;
    Ok(ExportPlan {
        root: root.to_owned(),
        index,
        explicit: explicit.clone(),
        filtered: query.domain() != CoreEventRangeDomain::All
            || query.filters() != &CoreEventRangeFilters::default(),
        db,
        preview,
    })
}

#[derive(Clone)]
struct OriginalMemberInfo {
    path: String,
    sha256: String,
    bytes: u64,
}

fn original_member_bytes(
    root: &Path,
    index: &VerifiedIndex,
    archive_owned: bool,
) -> Result<BTreeMap<(String, [u8; 32]), OriginalMemberInfo>> {
    let mut bytes = BTreeMap::new();
    if !archive_owned {
        return Ok(bytes);
    }
    let mut requested = BTreeMap::<String, Vec<(SourceKey, String, [u8; 32])>>::new();
    for certificate in &index.try_manifest()?.sources {
        if certificate.observation().source().source_format() != "ctx_archive_v1" {
            return Err(invalid(
                "archive-owned export requires committed original-member references",
            ));
        }
        let owned = crate::retained::OwnedMember::decode(certificate.observation())?;
        if !crate::is_digest(&owned.snapshot)
            || !owned
                .member
                .strip_prefix("members/")
                .and_then(|s| s.strip_suffix(".jsonl"))
                .is_some_and(crate::is_digest)
        {
            return Err(invalid("invalid committed original-member reference"));
        }
        requested.entry(owned.snapshot).or_default().push((
            certificate.observation().source().clone(),
            owned.member,
            *certificate.content_digest(),
        ));
    }
    for (snapshot, references) in requested {
        let archive = root.join("archives").join(&snapshot);
        let manifest = crate::io::read_manifest(&archive)?;
        if manifest.snapshot_id()? != snapshot {
            return Err(invalid(
                "owned archive manifest differs from committed snapshot",
            ));
        }
        let requested_paths = references
            .iter()
            .map(|(_, path, _)| path.as_str())
            .collect::<BTreeSet<_>>();
        let mut found = BTreeMap::<String, SessionMember>::new();
        crate::io::visit_members(&archive, |member| {
            if requested_paths.contains(member.path.as_str()) {
                found.insert(member.path.clone(), member);
            }
            Ok(())
        })?;
        for (source, path, content_digest) in references {
            let member = found
                .get(&path)
                .ok_or_else(|| invalid("committed archive member is missing from inventory"))?;
            if member.sha256 != hex(&content_digest) {
                return Err(invalid(
                    "committed archive member differs from its certificate",
                ));
            }
            let mapped_session = crate::restore::session_for_source(&source, member.session_id)?;
            let info = OriginalMemberInfo {
                path: path.clone(),
                sha256: member.sha256.clone(),
                bytes: member.bytes,
            };
            let key = (hex(&source.identity().digest()), mapped_session.digest());
            if let Some(previous) = bytes.insert(key, info.clone()) {
                if previous.path != info.path
                    || previous.sha256 != info.sha256
                    || previous.bytes != info.bytes
                {
                    return Err(invalid(
                        "source has conflicting committed archive member metadata",
                    ));
                }
            }
        }
    }
    Ok(bytes)
}

fn original_identities(
    root: &Path,
    index: &VerifiedIndex,
) -> Result<BTreeMap<[u8; 32], ArchiveIdentity>> {
    let owned = crate::is_archive_root(root)?;
    let mut origins = BTreeMap::new();
    for certificate in &index.try_manifest()?.sources {
        let observation = certificate.observation();
        if !owned {
            if observation.source().source_format() == "ctx_archive_v1" {
                return Err(invalid(
                    "restored history requires its archive-owned root for faithful export",
                ));
            }
            continue;
        }
        if observation.source().source_format() != "ctx_archive_v1" {
            return Err(invalid(
                "archive-owned export requires committed original-member references",
            ));
        }
        let member = crate::retained::OwnedMember::decode(observation)?;
        let identity = if let Some(identity) = member.identity {
            identity
        } else {
            if !crate::is_digest(&member.snapshot) {
                return Err(invalid("invalid committed original-member reference"));
            }
            let manifest = crate::io::read_manifest(&root.join("archives").join(&member.snapshot))?;
            if manifest.snapshot_id()? != member.snapshot {
                return Err(invalid(
                    "owned archive manifest differs from committed snapshot",
                ));
            }
            manifest.identity
        };
        origins.insert(observation.source().identity().digest(), identity);
    }
    Ok(origins)
}

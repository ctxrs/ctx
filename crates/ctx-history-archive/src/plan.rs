//! Complete event selection and whole-conversation scope on one pinned reader.

pub mod summary;

use crate::{
    hex, invalid, ArchiveIdentity, ExportReceipt, Result, Selection, SessionMember, SourceKey,
    VerifiedIndex,
};
use ctx_history_index::{CoreEventRangeDomain, CoreEventRangeFilters, CoreEventRangeSelection};
use rusqlite::{params, Connection};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use summary::{ConversationPreview, ExportPreview};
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
    let planned = index.plan_archive_selection_with_control(
        query,
        limit,
        after,
        |session_id, source_digest| {
            (explicit.sources.is_empty() || explicit.sources.contains(&hex(&source_digest)))
                && explicit.includes_session(session_id)
                && !origins
                    .get(&source_digest)
                    .is_some_and(|origin| origin != &identity)
        },
        &mut control,
    )?;

    // SQLite's temporary database uses OS delete-on-close semantics, including
    // abrupt process termination. Its bounded cache can still spill to disk.
    let db = Connection::open("")?;
    db.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048;
        CREATE TABLE selected_sessions(id TEXT PRIMARY KEY, source TEXT NOT NULL, stable TEXT NOT NULL, matches INTEGER NOT NULL);
        CREATE INDEX selected_sources ON selected_sessions(source); BEGIN;")?;
    let mut total_member_bytes = 0_u64;
    let mut aggregate_members = BTreeSet::<(String, String)>::new();
    {
        let mut insert = db.prepare("INSERT INTO selected_sessions VALUES (?1,?2,?3,?4)")?;
        for selected in &planned.selected_sessions {
            control()?;
            insert.execute(params![
                selected.session_digest_hex,
                selected.source_digest_hex,
                serde_json::to_string(&selected.session_id)?,
                selected.matched_records
            ])?;
            if archive_owned {
                let member = member_bytes
                    .get(&(
                        selected.source_digest_hex.clone(),
                        selected.session_id.digest(),
                    ))
                    .ok_or_else(|| {
                        invalid(
                            "committed archive member metadata is missing for selected conversation",
                        )
                    })?;
                if aggregate_members.insert((member.path.clone(), member.sha256.clone())) {
                    total_member_bytes = total_member_bytes
                        .checked_add(member.bytes)
                        .ok_or_else(|| invalid("member byte count overflow"))?;
                }
            } else {
                total_member_bytes = total_member_bytes
                    .checked_add(selected.native_member_bytes)
                    .ok_or_else(|| invalid("member byte count overflow"))?;
            }
        }
    }
    db.execute_batch("COMMIT")?;

    let mut conversations = Vec::with_capacity(planned.conversations.len());
    for conversation in planned.conversations {
        control()?;
        let bytes = if archive_owned {
            member_bytes
                .get(&(
                    conversation.source_digest_hex.clone(),
                    conversation.session_id.digest(),
                ))
                .ok_or_else(|| {
                    invalid(
                        "committed archive member metadata is missing for selected conversation",
                    )
                })?
                .bytes
        } else {
            conversation.native_member_bytes
        };
        conversations.push(ConversationPreview::from_indexed(conversation, bytes));
    }

    let preview = ExportPreview {
        generation_id: index.generation_id().to_owned(),
        identity,
        excluded_identities,
        workspace: query.filters().workspace.clone(),
        since_unix_ms: query.since_unix_ms(),
        until_unix_ms: query.until_unix_ms(),
        selection_complete: true,
        selected_conversations: planned.selected_sessions.len() as u64,
        member_bytes: total_member_bytes,
        scope: planned.aggregate_scope.into(),
        conversations,
        conversations_truncated: planned.conversations_truncated,
        next_after: planned.next_after,
        preview_limit: limit,
        preview_after: after.map(str::to_owned),
    };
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

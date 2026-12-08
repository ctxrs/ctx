//! Creator declarations retained in source certificates, independent of archive paths.
use std::collections::BTreeMap;

use ctx_history_core::SourceObservation;

use crate::{invalid, retained::OwnedMember, ArchiveIdentity, Result, VerifiedIndex};

pub(crate) const OBSERVATION_KIND: &str = "archive-owned-member-v2";
type LocalCodexAliases = BTreeMap<[u8; 32], (ctx_history_core::StableEntityId, bool)>;
type LocalCodexSessionAliases = BTreeMap<
    [u8; 32],
    (
        ctx_history_core::StableEntityId,
        ctx_history_core::StableEntityId,
    ),
>;

impl OwnedMember {
    pub(crate) fn decode(observation: &SourceObservation) -> Result<Self> {
        if observation.revision_kind() == crate::retained::OBSERVATION_KIND {
            return Ok(serde_json::from_slice(observation.revision())?);
        }
        if observation.revision_kind() != OBSERVATION_KIND {
            return Err(invalid("unsupported committed archive member reference"));
        }
        let mut bytes = observation.revision();
        let mut read = || -> Result<String> {
            let prefix = bytes
                .get(..2)
                .ok_or_else(|| invalid("truncated archive declaration"))?;
            let size = usize::from(u16::from_be_bytes([prefix[0], prefix[1]]));
            let value = bytes
                .get(2..2 + size)
                .ok_or_else(|| invalid("truncated archive declaration"))?;
            let value = std::str::from_utf8(value)
                .map_err(|_| invalid("invalid archive declaration UTF-8"))?
                .to_owned();
            bytes = &bytes[2 + size..];
            Ok(value)
        };
        let member = Self {
            snapshot: read()?,
            member: read()?,
            identity: Some(ArchiveIdentity {
                origin: read()?,
                view: read()?,
            }),
        };
        if !bytes.is_empty() {
            return Err(invalid("trailing archive declaration bytes"));
        }
        if let Some(identity) = &member.identity {
            identity.validate()?;
        }
        Ok(member)
    }

    /// Length-prefixed UTF-8 stays below the source observation's 4-KiB limit
    /// even for two maximum-length labels consisting entirely of JSON escapes.
    pub(crate) fn encode(&self, identity: &ArchiveIdentity) -> Result<Vec<u8>> {
        identity.validate()?;
        let mut bytes = Vec::new();
        for value in [
            &self.snapshot,
            &self.member,
            &identity.origin,
            &identity.view,
        ] {
            let len =
                u16::try_from(value.len()).map_err(|_| invalid("archive declaration too long"))?;
            bytes.extend_from_slice(&len.to_be_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
        Ok(bytes)
    }
}

/// Read only metadata belonging to the pinned generation. Older certificates
/// without retained declarations remain readable and omit these labels.
pub fn source_identities(index: &VerifiedIndex) -> Result<BTreeMap<[u8; 32], ArchiveIdentity>> {
    if !index.has_archive_sources() {
        return Ok(BTreeMap::new());
    }
    let manifest = index.try_manifest()?;
    let mut sources = BTreeMap::new();
    for certificate in &manifest.sources {
        let observation = certificate.observation();
        if observation.source().source_format() == "ctx_archive_v1"
            && observation.revision_kind() == OBSERVATION_KIND
        {
            if let Some(identity) = OwnedMember::decode(observation)?.identity {
                sources.insert(observation.source().identity().digest(), identity);
            }
        }
    }
    Ok(sources)
}

/// Read provenance and bind authenticated local archive session coordinates to
/// the pinned reader. The caller supplies the same data root used to open it.
pub fn bind_local_source_identities(
    root: Option<&std::path::Path>,
    index: &mut VerifiedIndex,
) -> Result<BTreeMap<[u8; 32], ArchiveIdentity>> {
    let mut identities = source_identities(index)?;
    if let Some(root) = root {
        let (aliases, session_aliases) = local_codex_logical_sessions(root, index)?;
        for (&source, &(session, _)) in &aliases {
            if let Some(identity) = identities.get(&source).cloned() {
                identities
                    .entry(session.source_digest())
                    .or_insert(identity);
            }
        }
        index.set_archive_logical_sessions(aliases);
        index.set_archive_session_aliases(session_aliases);
    }
    Ok(identities)
}

/// Resolve original Codex session coordinates for the local restore query
/// adapter. Revalidate each committed inventory and its destination binding.
/// Creator labels remain provenance and never qualify as native authority.
fn local_codex_logical_sessions(
    root: &std::path::Path,
    index: &VerifiedIndex,
) -> Result<(LocalCodexAliases, LocalCodexSessionAliases)> {
    use ctx_history_core::codex_session::{
        codex_logical_session_id, CODEX_PROMPT_HISTORY_FORMAT, CODEX_ROLLOUT_FORMAT,
    };

    let mut resolved = BTreeMap::new();
    let mut session_aliases = BTreeMap::new();
    if !index.has_archive_sources() {
        return Ok((resolved, session_aliases));
    }
    let mut snapshots = BTreeMap::<_, BTreeMap<_, _>>::new();
    for certificate in &index.try_manifest()?.sources {
        let observation = certificate.observation();
        if observation.source().source_format() != "ctx_archive_v1"
            || !matches!(
                observation.revision_kind(),
                OBSERVATION_KIND | crate::retained::OBSERVATION_KIND
            )
        {
            continue;
        }
        let owned = OwnedMember::decode(observation)?;
        if !crate::is_digest(&owned.snapshot) {
            return Err(invalid("invalid committed original-member snapshot"));
        }
        snapshots
            .entry(owned.snapshot)
            .or_default()
            .entry(owned.member)
            .or_insert_with(Vec::new)
            .push(certificate);
    }

    for (snapshot, members) in snapshots {
        let archive = root.join("archives").join(&snapshot);
        let manifest = match crate::io::read_manifest(&archive) {
            Err(crate::ArchiveError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                // A portable index can still be read without its owned files.
                continue;
            }
            result => result?,
        };
        if manifest.snapshot_id()? != snapshot {
            return Err(invalid(
                "owned archive manifest differs from committed snapshot",
            ));
        }
        let binding = crate::ImportBinding {
            namespace: "personal".to_owned(),
            identity: manifest.identity,
        };
        let mut verified_aliases = BTreeMap::new();
        let visit = crate::io::visit_members(&archive, |member| {
            let Some(certificates) = members.get(&member.path) else {
                return Ok(());
            };
            let format = member.source.source_format();
            if member.source.provider() != "codex"
                || !matches!(format, CODEX_ROLLOUT_FORMAT | CODEX_PROMPT_HISTORY_FORMAT)
            {
                return Ok(());
            }
            for certificate in certificates {
                let source = certificate.observation().source();
                // Existing roots may contain hosted v1 projections, while
                // current local restores retain the member provider in v2.
                // Match the committed source descriptor before deriving its
                // logical-session alias so both generations remain readable.
                let hosted = crate::mapped_source(&binding, &member)?;
                let local = crate::mapped_source_local(&binding, &member)?;
                if member.sha256 != crate::hex(certificate.content_digest()) {
                    return Err(invalid(
                        "owned archive member differs from committed source",
                    ));
                }
                let page = index.core_source_event_page(source, None, 1)?;
                let Some(event) = page.items.first() else {
                    continue;
                };
                let Some(native_id) = event.provider_session_id.as_deref() else {
                    continue;
                };
                if let Some(portable) = codex_logical_session_id(&member.source, native_id)? {
                    let logical_session = if hosted.exact_descriptor_eq(source) {
                        crate::mapped_session(&binding, portable)?
                    } else if local.exact_descriptor_eq(source) {
                        crate::mapped_session_local(&binding, member.source.provider(), portable)?
                    } else {
                        continue;
                    };
                    let hosted_alias = crate::mapped_session(&binding, member.session_id)?;
                    session_aliases.insert(hosted_alias.digest(), (hosted_alias, logical_session));
                    verified_aliases.insert(
                        source.identity().digest(),
                        (logical_session, format == CODEX_ROLLOUT_FORMAT),
                    );
                }
            }
            Ok(())
        });
        match visit {
            Err(crate::ArchiveError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            }
            result => {
                result?;
                resolved.append(&mut verified_aliases);
            }
        }
    }
    Ok((resolved, session_aliases))
}

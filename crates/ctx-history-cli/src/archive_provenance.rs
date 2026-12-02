use std::{collections::BTreeMap, path::Path};

use ctx_history_index::VerifiedIndex;
use ctx_history_read_application::{
    ArchiveLabelAuthority, ArchiveProvenance, ArchiveProvenanceMap,
};

#[cfg(test)]
pub(crate) fn load(
    index: &VerifiedIndex,
) -> Result<ArchiveProvenanceMap, ctx_history_archive::ArchiveError> {
    Ok(project(ctx_history_archive::source_identities(index)?))
}

pub(crate) fn load_generation(
    index: &mut VerifiedIndex,
    root: Option<&Path>,
) -> Result<ArchiveProvenanceMap, ctx_history_archive::ArchiveError> {
    Ok(project(ctx_history_archive::bind_local_source_identities(
        root, index,
    )?))
}

fn project(
    identities: BTreeMap<[u8; 32], ctx_history_archive::ArchiveIdentity>,
) -> ArchiveProvenanceMap {
    ArchiveProvenanceMap(
        identities
            .into_iter()
            .map(|(source, identity)| {
                (
                    source,
                    ArchiveProvenance {
                        origin: identity.origin,
                        view: identity.view,
                        label_authority: ArchiveLabelAuthority::ArchiveCreator,
                    },
                )
            })
            .collect(),
    )
}

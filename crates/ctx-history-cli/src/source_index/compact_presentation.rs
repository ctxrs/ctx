use std::path::Path;

use anyhow::Result;
use ctx_history_index::VerifiedIndex;
use ctx_history_read_application::{
    GenerationRead, GenerationReadRequest, GenerationReadTarget, RetainedPeerRead,
};

pub(super) fn generation_read(
    mut index: VerifiedIndex,
    request: &GenerationReadRequest,
    data_root: Option<&Path>,
) -> Result<GenerationRead> {
    let mut retained_peer = match request.retained_peer {
        RetainedPeerRead::Omit => None,
        RetainedPeerRead::IfAvailable => open_retained_peer(&mut index)?,
        RetainedPeerRead::Deferred => None,
    };
    let provenance = crate::archive_provenance::load_generation(&mut index, data_root)?;
    if let Some(peer) = retained_peer.as_mut() {
        // Compact references resolve against logical session IDs. Bind the
        // retained reader with the same archive provenance as the active one
        // before probing it, otherwise a restored physical prefix can create a
        // false ambiguity with its logical active-generation counterpart.
        let _ = crate::archive_provenance::load_generation(peer, data_root)?;
    }
    Ok(GenerationRead::new(index, retained_peer).with_archive_provenance(provenance))
}

pub(crate) fn open_generation_read(
    data_root: &Path,
    request: &GenerationReadRequest,
) -> Result<GenerationRead> {
    let root = super::shared::index_root(data_root);
    let index = match &request.target {
        GenerationReadTarget::Active => match request.retained_peer {
            RetainedPeerRead::Omit => super::shared::open_index(data_root)?,
            RetainedPeerRead::IfAvailable | RetainedPeerRead::Deferred => {
                super::shared::open_index_with_retained_peer(data_root)?
            }
        },
        GenerationReadTarget::Exact(generation_id) => match request.retained_peer {
            RetainedPeerRead::Omit => {
                VerifiedIndex::open_pinned_generation_for_query(&root, generation_id)?
            }
            RetainedPeerRead::IfAvailable | RetainedPeerRead::Deferred => {
                VerifiedIndex::open_pinned_generation_with_retained_peer_for_query(
                    &root,
                    generation_id,
                )?
            }
        },
    };
    generation_read(index, request, Some(data_root))
}

fn open_retained_peer(current: &mut VerifiedIndex) -> Result<Option<VerifiedIndex>> {
    let retained_peer = current.take_retained_generation_peer_for_reader()?;
    Ok(retained_peer)
}

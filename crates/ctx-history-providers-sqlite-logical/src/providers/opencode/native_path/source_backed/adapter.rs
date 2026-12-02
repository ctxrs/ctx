use std::{
    ffi::OsString,
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::Mutex,
};

use ctx_history_capture_runtime::decode_document_full_snapshot_checkpoint;
use ctx_history_core::{CaptureProvider, CertifiedSource, SourceAnchorScope, SourceKey};
use sha2::{Digest, Sha256};

use super::{
    observe_logical_source_with_progress_scoped,
    open_root_authorized_snapshot_retained_with_progress,
    opencode_family_source_backed_registrations, retain_root_authorized_source, scan_pinned_source,
    OpenCodeAuthorizedSnapshot, OpenCodeLogicalObservation, OpenCodeScanOutput,
    OpenCodeSourceBackedError, OpenCodeSourceBackedRegistration, OpenCodeSourceBackedResult,
    SourceBackedCurrentSourceProgress, PARSER_REVISION, SQLITE_SOURCE_INVALID_REASON,
};
use crate::{
    common::io::ProviderSourceRoot,
    provider::source_backed::{
        family::document::{
            ChangedDocumentSink, CompleteDocumentTree, DocumentLeafFingerprint,
            DocumentSourceTerminal, ObservedDocumentLeaf, ReplacementDocumentTree,
        },
        SourceBackedRouteError, SourceBackedRouteErrorKind, SourceBackedRouteResult,
    },
    provider_sources::{
        sqlite_retry_decision, SqliteRetryDecision, SqliteSourceAccessError,
        SqliteSourceReadSnapshot, SqliteSourceReplayFence, SqliteSourceTerminalFence,
    },
    CaptureError, ProviderSource,
};

#[derive(Debug)]
pub struct OpenCodeDocumentTreeAdapter<B> {
    data_root: PathBuf,
    registration: OpenCodeSourceBackedRegistration,
    path: PathBuf,
    source_scope: SourceAnchorScope,
    binding: PhantomData<fn() -> B>,
}

#[derive(Debug)]
pub enum OpenCodeTreeAuthority {
    Present,
    Missing {
        source_root: ProviderSourceRoot,
        database_leaf: OsString,
        tree_fingerprint: [u8; 32],
    },
}

pub struct OpenCodeDocumentLeaf {
    observation: Option<OpenCodeLogicalObservation>,
    snapshot: Mutex<Option<SqliteSourceReadSnapshot>>,
    terminal_fence: Mutex<Option<SqliteSourceTerminalFence>>,
    replay: Option<OpenCodeReplayLeaf>,
}

struct OpenCodeReplayLeaf {
    source: SourceKey,
    physical_fence: SqliteSourceReplayFence,
    leaf_fingerprint: [u8; 32],
}

type OpenCodeDocumentTree = CompleteDocumentTree<OpenCodeDocumentLeaf, OpenCodeTreeAuthority>;

impl<B: crate::LogicalSqliteRuntimeBinding> ReplacementDocumentTree
    for OpenCodeDocumentTreeAdapter<B>
{
    type Lifecycle = B::Lifecycle;
    type Spool = B::Spool;
    type RouteControl = B::RouteControl;
    type Leaf = OpenCodeDocumentLeaf;
    type TreeAuthority = OpenCodeTreeAuthority;

    fn parser_revision(&self) -> &'static str {
        PARSER_REVISION
    }

    fn owns_source(&self, source: &SourceKey) -> bool {
        self.registration.owns_source(source, self.source_scope)
    }

    fn discover_complete(&self) -> SourceBackedRouteResult<OpenCodeDocumentTree> {
        discover_document_tree(
            &self.data_root,
            &self.path,
            self.registration.dialect,
            self.source_scope,
        )
        .map_err(route_error)
    }

    fn discover_complete_with_progress(
        &self,
        base_sources: &[CertifiedSource],
        report_progress: &mut dyn FnMut(
            SourceBackedCurrentSourceProgress,
        ) -> SourceBackedRouteResult<()>,
    ) -> SourceBackedRouteResult<OpenCodeDocumentTree> {
        discover_document_tree_with_progress(
            &self.data_root,
            &self.path,
            self.registration.dialect,
            self.source_scope,
            base_sources,
            report_progress,
        )
        .map_err(route_error)
    }

    fn scan_changed(
        &self,
        authority: &Self::TreeAuthority,
        leaf: &Self::Leaf,
        sink: &mut ChangedDocumentSink<'_, '_, B::Lifecycle, B::Spool>,
    ) -> SourceBackedRouteResult<DocumentSourceTerminal> {
        let OpenCodeTreeAuthority::Present = authority else {
            return Err(SourceBackedRouteError::new(
                SourceBackedRouteErrorKind::Internal,
                "missing OpenCode-family tree unexpectedly contained a leaf",
            ));
        };
        let observation = leaf.observation.as_ref().ok_or_else(|| {
            source_internal("exact OpenCode-family replay unexpectedly required a logical scan")
        })?;
        let snapshot = leaf
            .snapshot
            .lock()
            .map_err(|_| source_internal("OpenCode-family snapshot lock was poisoned"))?
            .take()
            .ok_or_else(|| source_internal("OpenCode-family snapshot was already consumed"))?;
        let scan = scan_pinned_source(
            &self.path,
            self.registration.dialect,
            observation,
            snapshot,
            &mut |output| match output {
                OpenCodeScanOutput::Begin(source) => sink.begin_source(source).map_err(Into::into),
                OpenCodeScanOutput::CompletedBytes(bytes) => {
                    sink.report_completed_bytes(bytes).map_err(Into::into)
                }
                OpenCodeScanOutput::Document(document) => {
                    sink.emit_core_record(document).map_err(Into::into)
                }
                OpenCodeScanOutput::Rejection(rejection) => {
                    sink.record_rejection(rejection);
                    Ok(())
                }
                OpenCodeScanOutput::Progress(progress) => sink
                    .report_current_source_progress(progress)
                    .map_err(Into::into),
            },
        )
        .map_err(route_error)?;
        if !scan.source.exact_descriptor_eq(&observation.source) {
            return Err(source_changed(
                "OpenCode-family projection did not match its logical observation",
            ));
        }
        install_terminal_fence(leaf, scan.terminal_fence)?;
        let observation = scan.certificate.observation().clone();
        Ok(DocumentSourceTerminal {
            source: scan.source,
            opening: observation.clone(),
            closing: observation,
            parser_revision: PARSER_REVISION,
            content_digest: *scan.certificate.content_digest(),
            counts: scan.certificate.counts(),
        })
    }

    fn revalidate_complete(
        &self,
        tree: &OpenCodeDocumentTree,
    ) -> SourceBackedRouteResult<[u8; 32]> {
        match &tree.authority {
            OpenCodeTreeAuthority::Present => {
                let [observed] = tree.leaves.as_slice() else {
                    return Err(source_internal(
                        "present OpenCode-family tree must contain exactly one leaf",
                    ));
                };
                let leaf = &observed.provider_leaf;
                if let Some(replay) = &leaf.replay {
                    replay
                        .physical_fence
                        .revalidate()
                        .map_err(|error| route_error(error.into()))?;
                    let current_fingerprint =
                        admitted_leaf_fingerprint(&replay.source, replay.physical_fence.revision());
                    if current_fingerprint != replay.leaf_fingerprint
                        || current_fingerprint != tree.tree_fingerprint
                    {
                        return Err(source_changed(
                            "OpenCode-family replay revision changed during staging",
                        ));
                    }
                    return Ok(current_fingerprint);
                }
                if let Some(snapshot) = leaf
                    .snapshot
                    .lock()
                    .map_err(|_| source_internal("OpenCode-family snapshot lock was poisoned"))?
                    .take()
                {
                    let fence = snapshot.seal().map_err(|error| route_error(error.into()))?;
                    install_terminal_fence(leaf, fence)?;
                }
                retained_terminal_fence(leaf)?
                    .revalidate()
                    .map_err(|error| route_error(error.into()))?;
                Ok(tree.tree_fingerprint)
            }
            OpenCodeTreeAuthority::Missing {
                source_root,
                database_leaf,
                tree_fingerprint,
            } => {
                revalidate_missing_database(source_root, database_leaf).map_err(route_error)?;
                Ok(*tree_fingerprint)
            }
        }
    }

    fn durable_replay_source(
        &self,
        _authority: &Self::TreeAuthority,
        leaf: &Self::Leaf,
    ) -> SourceBackedRouteResult<Option<SourceKey>> {
        Ok(leaf
            .replay
            .as_ref()
            .map(|replay| replay.source.clone())
            .or_else(|| {
                leaf.observation
                    .as_ref()
                    .map(|observation| observation.source.clone())
            }))
    }
}

pub fn adapter<B: crate::LogicalSqliteRuntimeBinding>(
    source: ProviderSource,
    data_root: &Path,
) -> std::result::Result<OpenCodeDocumentTreeAdapter<B>, &'static str> {
    adapter_scoped(source, data_root, SourceAnchorScope::Unqualified)
}

pub fn adapter_scoped<B: crate::LogicalSqliteRuntimeBinding>(
    source: ProviderSource,
    data_root: &Path,
    source_scope: SourceAnchorScope,
) -> std::result::Result<OpenCodeDocumentTreeAdapter<B>, &'static str> {
    let registration = registration_for_provider(source.provider)
        .ok_or("provider is not part of the OpenCode SQLite family")?;
    Ok(OpenCodeDocumentTreeAdapter {
        data_root: data_root.to_path_buf(),
        registration,
        path: source.path.clone(),
        source_scope,
        binding: PhantomData,
    })
}

fn registration_for_provider(
    provider: CaptureProvider,
) -> Option<OpenCodeSourceBackedRegistration> {
    opencode_family_source_backed_registrations()
        .into_iter()
        .find(|registration| registration.provider() == provider)
}

fn discover_document_tree(
    data_root: &Path,
    path: &std::path::Path,
    dialect: &'static crate::provider::providers::opencode::OpenCodeSqliteDialect,
    source_scope: SourceAnchorScope,
) -> OpenCodeSourceBackedResult<OpenCodeDocumentTree> {
    discover_document_tree_with_progress(data_root, path, dialect, source_scope, &[], &mut |_| {
        Ok(())
    })
}

#[cfg(test)]
pub(super) fn discover_document_tree_for_test(
    data_root: &Path,
    path: &Path,
    dialect: &'static crate::provider::providers::opencode::OpenCodeSqliteDialect,
) -> OpenCodeSourceBackedResult<()> {
    discover_document_tree(data_root, path, dialect, SourceAnchorScope::Unqualified).map(drop)
}

fn discover_document_tree_with_progress(
    data_root: &Path,
    path: &std::path::Path,
    dialect: &'static crate::provider::providers::opencode::OpenCodeSqliteDialect,
    source_scope: SourceAnchorScope,
    base_sources: &[CertifiedSource],
    report_progress: &mut dyn FnMut(
        SourceBackedCurrentSourceProgress,
    ) -> SourceBackedRouteResult<()>,
) -> OpenCodeSourceBackedResult<OpenCodeDocumentTree> {
    if let Some(base) = exact_replay_base(base_sources, dialect.provider, source_scope) {
        match observe_exact_replay_tree(data_root, path, base) {
            Ok(Some(tree)) => return Ok(tree),
            Ok(None) => {}
            Err(OpenCodeSourceBackedError::SqliteSource(error))
                if sqlite_retry_decision(&error) == SqliteRetryDecision::RetrySourceTransition => {}
            Err(error) if source_missing(&error) => return observe_missing_document_tree(path),
            Err(error) => return Err(error),
        }
    }
    match observe_present_document_tree_with_progress(
        data_root,
        path,
        dialect,
        source_scope,
        base_sources,
        report_progress,
    ) {
        Ok(tree) => Ok(tree),
        Err(error) if source_missing(&error) => observe_missing_document_tree(path),
        Err(error) => Err(error),
    }
}

pub(super) fn exact_replay_base(
    base_sources: &[CertifiedSource],
    provider: CaptureProvider,
    source_scope: SourceAnchorScope,
) -> Option<&CertifiedSource> {
    let registration = registration_for_provider(provider)?;
    let [base] = base_sources else {
        return None;
    };
    (base.parser_revision() == PARSER_REVISION
        && registration.owns_source(base.observation().source(), source_scope)
        && decode_document_full_snapshot_checkpoint(base).is_ok())
    .then_some(base)
}

fn observe_exact_replay_tree(
    data_root: &Path,
    path: &Path,
    base: &CertifiedSource,
) -> OpenCodeSourceBackedResult<Option<OpenCodeDocumentTree>> {
    let Ok(checkpoint) = decode_document_full_snapshot_checkpoint(base) else {
        return Ok(None);
    };
    let retained = retain_root_authorized_source(data_root, path)?;
    let physical_fence = match retained
        .sqlite_authority
        .observe_replay_fence(&retained.database_leaf)
    {
        Ok(fence) => fence,
        Err(error) if error.is_source_changed() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let physical_revision = *physical_fence.revision();
    let source = base.observation().source().clone();
    let leaf_fingerprint = admitted_leaf_fingerprint(&source, &physical_revision);
    if checkpoint.physical_fingerprint() != leaf_fingerprint {
        return Ok(None);
    }
    Ok(Some(CompleteDocumentTree::new(
        leaf_fingerprint,
        vec![ObservedDocumentLeaf::with_durable_replay(
            DocumentLeafFingerprint::new(leaf_fingerprint),
            OpenCodeDocumentLeaf {
                observation: None,
                snapshot: Mutex::new(None),
                terminal_fence: Mutex::new(None),
                replay: Some(OpenCodeReplayLeaf {
                    source,
                    physical_fence,
                    leaf_fingerprint,
                }),
            },
            true,
        )],
        OpenCodeTreeAuthority::Present,
    )))
}

#[cfg(test)]
pub(super) fn observes_exact_replay_for_test(
    data_root: &Path,
    path: &Path,
    base: &CertifiedSource,
) -> OpenCodeSourceBackedResult<bool> {
    observe_exact_replay_tree(data_root, path, base).map(|tree| tree.is_some())
}

fn observe_present_document_tree_with_progress(
    data_root: &Path,
    path: &std::path::Path,
    dialect: &'static crate::provider::providers::opencode::OpenCodeSqliteDialect,
    source_scope: SourceAnchorScope,
    base_sources: &[CertifiedSource],
    report_progress: &mut dyn FnMut(
        SourceBackedCurrentSourceProgress,
    ) -> SourceBackedRouteResult<()>,
) -> OpenCodeSourceBackedResult<OpenCodeDocumentTree> {
    let authorized =
        open_root_authorized_snapshot_retained_with_progress(data_root, path, report_progress)?;
    let observation = observe_logical_source_with_progress_scoped(
        &authorized.sqlite_snapshot,
        dialect,
        source_scope,
        base_sources,
        report_progress,
    );
    let observation = match observation {
        Ok(observation) => observation,
        Err(error) => return Err(abort_authorized_snapshot(authorized, error)),
    };
    let leaf_fingerprint = DocumentLeafFingerprint::new(admitted_leaf_fingerprint(
        &observation.source,
        authorized.sqlite_snapshot.evidence().physical_revision(),
    ));
    let replay_from_frontier = authorized
        .sqlite_snapshot
        .admitted_revision_is_replay_safe();
    let tree_fingerprint = leaf_fingerprint.as_bytes();
    Ok(CompleteDocumentTree::new(
        tree_fingerprint,
        vec![ObservedDocumentLeaf::with_durable_replay(
            leaf_fingerprint,
            OpenCodeDocumentLeaf {
                observation: Some(observation),
                snapshot: Mutex::new(Some(authorized.sqlite_snapshot)),
                terminal_fence: Mutex::new(None),
                replay: None,
            },
            replay_from_frontier,
        )],
        OpenCodeTreeAuthority::Present,
    ))
}

fn abort_authorized_snapshot(
    authorized: OpenCodeAuthorizedSnapshot,
    primary: OpenCodeSourceBackedError,
) -> OpenCodeSourceBackedError {
    abort_opencode_snapshot(authorized.sqlite_snapshot, primary)
}

pub(super) fn abort_opencode_snapshot(
    snapshot: SqliteSourceReadSnapshot,
    primary: OpenCodeSourceBackedError,
) -> OpenCodeSourceBackedError {
    match snapshot.abort() {
        Ok(()) => primary,
        Err(cleanup) => OpenCodeSourceBackedError::Route(
            crate::provider::source_backed::combine_primary_and_cleanup_route_errors(
                route_error(primary),
                route_error(cleanup.into()),
            ),
        ),
    }
}

fn admitted_leaf_fingerprint(source: &SourceKey, physical_revision: &[u8; 32]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"ctx.opencode-family-admitted-sqlite-revision-v2\0");
    digest.update(source.exact_descriptor_digest());
    digest.update((PARSER_REVISION.len() as u64).to_be_bytes());
    digest.update(PARSER_REVISION.as_bytes());
    digest.update(physical_revision);
    digest.finalize().into()
}

fn observe_missing_document_tree(
    path: &std::path::Path,
) -> OpenCodeSourceBackedResult<OpenCodeDocumentTree> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let database_leaf =
        path.file_name()
            .ok_or_else(|| CaptureError::InvalidProviderTranscriptPath {
                path: path.to_path_buf(),
                reason: SQLITE_SOURCE_INVALID_REASON,
            })?;
    let source_root = ProviderSourceRoot::open(parent)?;
    revalidate_missing_database(&source_root, database_leaf)?;
    let mut tree = Sha256::new();
    tree.update(b"ctx.opencode-family-missing-sqlite-tree-v1\0");
    tree.update(source_root.authority_fingerprint());
    tree.update((database_leaf.as_encoded_bytes().len() as u64).to_be_bytes());
    tree.update(database_leaf.as_encoded_bytes());
    let tree_fingerprint = tree.finalize().into();
    Ok(CompleteDocumentTree::new(
        tree_fingerprint,
        Vec::new(),
        OpenCodeTreeAuthority::Missing {
            source_root,
            database_leaf: database_leaf.to_os_string(),
            tree_fingerprint,
        },
    ))
}

fn revalidate_missing_database(
    source_root: &ProviderSourceRoot,
    database_leaf: &std::ffi::OsStr,
) -> OpenCodeSourceBackedResult<()> {
    let directory = source_root.directory()?;
    match directory.open_child(database_leaf) {
        Err(error) if capture_error_is_not_found(&error) => {}
        Err(error) => return Err(error.into()),
        Ok(_) => return Err(CaptureError::SourceChangedDuringCapture.into()),
    }
    directory.revalidate()?;
    source_root.revalidate()?;
    Ok(())
}

fn capture_error_is_not_found(error: &CaptureError) -> bool {
    matches!(
        error,
        CaptureError::Io(io_error) | CaptureError::SystemIo { source: io_error, .. }
            if io_error.kind() == std::io::ErrorKind::NotFound
    )
}

fn install_terminal_fence(
    leaf: &OpenCodeDocumentLeaf,
    fence: SqliteSourceTerminalFence,
) -> SourceBackedRouteResult<()> {
    let mut terminal_fence = leaf
        .terminal_fence
        .lock()
        .map_err(|_| source_internal("OpenCode-family terminal fence lock was poisoned"))?;
    if terminal_fence.replace(fence).is_some() {
        return Err(source_internal(
            "OpenCode-family snapshot produced more than one terminal fence",
        ));
    }
    Ok(())
}

fn retained_terminal_fence(
    leaf: &OpenCodeDocumentLeaf,
) -> SourceBackedRouteResult<SqliteSourceTerminalFence> {
    leaf.terminal_fence
        .lock()
        .map_err(|_| source_internal("OpenCode-family terminal fence lock was poisoned"))?
        .clone()
        .ok_or_else(|| source_internal("OpenCode-family snapshot did not produce a terminal fence"))
}

fn source_missing(error: &OpenCodeSourceBackedError) -> bool {
    match error {
        OpenCodeSourceBackedError::Capture(error) => capture_error_is_not_found(error),
        OpenCodeSourceBackedError::SqliteSource(SqliteSourceAccessError::Io { source, .. }) => {
            source.kind() == std::io::ErrorKind::NotFound
        }
        _ => false,
    }
}

pub(super) fn route_error(error: OpenCodeSourceBackedError) -> SourceBackedRouteError {
    let error = match error {
        OpenCodeSourceBackedError::Route(error) => return error,
        error => error,
    };
    let kind = match &error {
        OpenCodeSourceBackedError::Capture(CaptureError::SourceChangedDuringCapture) => {
            SourceBackedRouteErrorKind::SourceChanged
        }
        OpenCodeSourceBackedError::SqliteSource(error) if error.is_snapshot_capacity_failure() => {
            SourceBackedRouteErrorKind::Unavailable
        }
        OpenCodeSourceBackedError::SqliteSource(error) if error.is_systemic_resource_failure() => {
            SourceBackedRouteErrorKind::ResourceUnavailable
        }
        OpenCodeSourceBackedError::SqliteSource(error) if error.is_source_changed() => {
            SourceBackedRouteErrorKind::SourceChanged
        }
        OpenCodeSourceBackedError::SqliteSource(error) if error.is_busy_or_locked() => {
            SourceBackedRouteErrorKind::ResourceUnavailable
        }
        OpenCodeSourceBackedError::Capture(CaptureError::Io(error))
            if crate::provider_sources::resource_exhaustion_io_error(error) =>
        {
            SourceBackedRouteErrorKind::ResourceUnavailable
        }
        OpenCodeSourceBackedError::Capture(CaptureError::SystemIo { source, .. })
            if crate::provider_sources::resource_exhaustion_io_error(source) =>
        {
            SourceBackedRouteErrorKind::ResourceUnavailable
        }
        OpenCodeSourceBackedError::Capture(CaptureError::Sqlite(error))
        | OpenCodeSourceBackedError::Sqlite(error)
            if crate::provider_sources::rusqlite_resource_failure(error) =>
        {
            SourceBackedRouteErrorKind::ResourceUnavailable
        }
        OpenCodeSourceBackedError::Capture(
            CaptureError::Io(error) | CaptureError::SystemIo { source: error, .. },
        ) if unavailable_io(error.kind()) => SourceBackedRouteErrorKind::Unavailable,
        OpenCodeSourceBackedError::SqliteSource(SqliteSourceAccessError::Io { source, .. })
            if unavailable_io(source.kind()) =>
        {
            SourceBackedRouteErrorKind::Unavailable
        }
        OpenCodeSourceBackedError::SqliteSource(
            SqliteSourceAccessError::SnapshotUnavailable { .. }
            | SqliteSourceAccessError::UnsupportedSidecarIdentity { .. },
        ) => SourceBackedRouteErrorKind::Unavailable,
        OpenCodeSourceBackedError::SqliteSource(error) if error.is_ctx_owned_corruption() => {
            SourceBackedRouteErrorKind::Internal
        }
        OpenCodeSourceBackedError::SqliteSource(SqliteSourceAccessError::ResourceUnavailable {
            ..
        }) => SourceBackedRouteErrorKind::ResourceUnavailable,
        _ => SourceBackedRouteErrorKind::InvalidSource,
    };
    SourceBackedRouteError::new(kind, error.to_string())
}

fn source_changed(detail: impl Into<String>) -> SourceBackedRouteError {
    SourceBackedRouteError::new(SourceBackedRouteErrorKind::SourceChanged, detail)
}

fn source_internal(detail: impl Into<String>) -> SourceBackedRouteError {
    SourceBackedRouteError::new(SourceBackedRouteErrorKind::Internal, detail)
}

fn unavailable_io(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    )
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn windows_system_io_not_found_and_unavailable_are_classified() {
        let sys_not_found = CaptureError::SystemIo {
            operation: "provider source open",
            source: io::Error::new(io::ErrorKind::NotFound, "missing on windows"),
        };
        assert!(capture_error_is_not_found(&sys_not_found));
        let wrapped = OpenCodeSourceBackedError::Capture(sys_not_found);
        assert!(source_missing(&wrapped));
        assert_eq!(
            route_error(wrapped).kind,
            SourceBackedRouteErrorKind::Unavailable
        );

        let sys_denied = OpenCodeSourceBackedError::Capture(CaptureError::SystemIo {
            operation: "provider source open",
            source: io::Error::new(io::ErrorKind::PermissionDenied, "denied on windows"),
        });
        assert!(!source_missing(&sys_denied));
        assert_eq!(
            route_error(sys_denied).kind,
            SourceBackedRouteErrorKind::Unavailable
        );
    }
}

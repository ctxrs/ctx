//! Diagnostic computation belongs to execution; the model contains only its data.
use crate::errors::{AdapterError, protocol_error};
use crate::query::QueryError;
pub use ctx_attribution_model::{
    core_search_for, core_search_for_resolved, import_all, projection_diagnostic,
};
use ctx_attribution_model::{new_diagnostic, *};
use ctx_history_snapshot_reader::SnapshotError;

pub(crate) fn from_adapter_error(error: &AdapterError) -> BlameDiagnostic {
    if matches!(
        error,
        AdapterError::Query(QueryError::AmbiguousWorktreeHeads)
    ) {
        return new_diagnostic(
            "ambiguous",
            BlameDiagnosticReason::RepositoryAmbiguous,
            "More than one worktree of this repository has a different HEAD commit.",
            None,
        );
    }
    from_protocol_error(&protocol_error(error))
}

pub(crate) fn from_protocol_error(error: &ProtocolError) -> BlameDiagnostic {
    use BlameDiagnosticReason as R;
    use ErrorClass as E;
    let (code, reason, message) = match error.class {
        E::NotMaterialized => (
            "not_materialized",
            R::ProjectionAbsent,
            "Blame data has not been indexed yet.",
        ),
        E::ProtocolMismatch | E::RebuildRequired => (
            "protocol_mismatch",
            R::ProjectionIncompatible,
            "The attribution index is incompatible with this ctx version.",
        ),
        E::MissingSource => (
            "source_unavailable",
            R::SourceUnavailable,
            "The source data required for this blame request is unavailable.",
        ),
        E::MissingRepository => (
            "repository_unavailable",
            R::RepositoryNotBound,
            "The repository required for this blame request is unavailable.",
        ),
        E::ResourceNotFound => (
            "resource_not_found",
            R::TargetNotIndexed,
            "No indexed agent evidence matches this blame target.",
        ),
        E::StaleFact => (
            "stale_fact",
            R::EvidenceStale,
            "The indexed evidence or continuation is stale. Restart this blame query.",
        ),
        E::LineOutOfRange => (
            "line_out_of_range",
            R::LineOutOfRange,
            "The requested line range is outside the committed file.",
        ),
        E::StaleSnapshot => (
            "stale_snapshot",
            R::RepositoryChanged,
            "The repository changed while ctx was evaluating blame.",
        ),
        E::Ambiguous => (
            "ambiguous",
            R::TargetOrRepositoryAmbiguous,
            "The blame target or repository selector is ambiguous.",
        ),
        E::OperationUnavailable => (
            "operation_unavailable",
            R::OperationNotCovered,
            "This attribution index does not cover the requested blame operation.",
        ),
        E::Corrupt => (
            "corrupt_graph",
            R::GraphCorrupt,
            "The attribution index cannot be read safely.",
        ),
        E::InvalidRequest => (
            "invalid_request",
            R::RequestInvalid,
            "The blame request or continuation is invalid. Repeat the query without --cursor.",
        ),
        E::Bounds => (
            "invalid_request",
            R::InvalidBounds,
            "The blame request exceeds a supported bound.",
        ),
        E::Sequence | E::Internal => (
            "invalid_response",
            R::GraphCorrupt,
            "The attribution result failed validation.",
        ),
    };
    let repair = matches!(
        error.class,
        E::NotMaterialized | E::ProtocolMismatch | E::RebuildRequired | E::Corrupt
    );
    let mut result = new_diagnostic(code, reason, message, repair.then(import_all));
    result.retryable = error.retryable;
    // Only canonical validated details can affect reasons/candidates; free-form errors stay internal.
    if error.validate().is_ok()
        && let Some(details) = &error.details
    {
        result.reason = details.reason;
        result.message = match details.reason {
            R::RepositorySelectorNotIndexed => {
                "No indexed repository matches the requested selector."
            }
            R::RepositoryNotBound => "The blame target is not bound to a repository.",
            R::CheckoutUnavailable => {
                "The repository checkout required for this blame request is unavailable."
            }
            R::GitUnavailable => "Git is unavailable for this blame request.",
            R::RepositoryAmbiguous => "More than one repository matches this blame target.",
            R::TargetAmbiguous => "More than one target matches this blame request.",
            R::CommitRewriteAmbiguous => {
                "More than one surviving commit matches the requested rewritten commit."
            }
            R::FileBlameNotCovered => "This attribution index does not cover file blame.",
            R::CommitBlameNotCovered => "This attribution index does not cover commit blame.",
            R::PullRequestBlameNotCovered => {
                "This attribution index does not cover pull request blame."
            }
            _ => message,
        };
        result.candidates = details.candidates.clone();
        result.candidates_truncated = details.candidates_truncated;
    }
    result
}

pub(crate) fn from_snapshot_error(error: &SnapshotError) -> BlameDiagnostic {
    use BlameDiagnosticReason as R;
    match error {
        SnapshotError::SchemaMismatch { .. } | SnapshotError::FingerprintMismatch { .. } => {
            new_diagnostic(
                "protocol_mismatch",
                R::ProjectionIncompatible,
                "The retained Core snapshot is incompatible with this ctx version.",
                Some(import_all()),
            )
        }
        SnapshotError::Corrupt(_) => new_diagnostic(
            "corrupt_core",
            R::GraphCorrupt,
            "The retained Core snapshot cannot be read safely.",
            None,
        ),
        SnapshotError::Bounds(_) => new_diagnostic(
            "bounds",
            R::InvalidBounds,
            "The retained Core snapshot exceeds a supported bound.",
            None,
        ),
        SnapshotError::UnsafePath(_) => new_diagnostic(
            "unsafe_path",
            R::RequestInvalid,
            "The retained Core snapshot path failed safety validation.",
            None,
        ),
        SnapshotError::NotFound(_) => new_diagnostic(
            "source_unavailable",
            R::SourceUnavailable,
            "The retained history required for this blame request is unavailable.",
            Some(import_all()),
        ),
        SnapshotError::LeaseConflict(_) | SnapshotError::ConcurrentGenerationChange(_) => {
            let mut result = new_diagnostic(
                "source_busy",
                R::SourceUnavailable,
                "The retained Core snapshot is temporarily busy.",
                None,
            );
            result.retryable = true;
            result
        }
    }
}

pub(crate) fn with_search_action(
    mut diagnostic: BlameDiagnostic,
    target: &BlameTarget,
) -> BlameDiagnostic {
    if matches!(
        diagnostic.reason,
        BlameDiagnosticReason::TargetNotIndexed
            | BlameDiagnosticReason::OperationNotCovered
            | BlameDiagnosticReason::FileBlameNotCovered
            | BlameDiagnosticReason::CommitBlameNotCovered
            | BlameDiagnosticReason::PullRequestBlameNotCovered
    ) {
        diagnostic.next_action = core_search_for(target);
    }
    diagnostic
}

/// Projects a verified revision mismatch while the caller observes automatic maintenance.
pub fn rebuilding_after_upgrade(
    mut diagnostic: BlameDiagnostic,
    progress: Option<MaterializationProgress>,
) -> BlameDiagnostic {
    diagnostic.error = "rebuilding";
    diagnostic.error_code = "rebuilding";
    diagnostic.message =
        "Blame data is rebuilding after upgrade. Retry when background indexing finishes.";
    diagnostic.retryable = true;
    diagnostic.progress = progress.map(Box::new);
    diagnostic.next_action = Some(BlameNextAction {
        kind: BlameNextActionKind::CheckStatus,
        argv: ["ctx", "status"].map(str::to_owned).to_vec(),
    });
    diagnostic
}

//! Pure diagnostic data. Execution owns error mapping and recovery decisions.
pub use crate::{BlameDiagnosticCandidate, BlameDiagnosticReason};
use crate::{BlameTarget, ResolvedBlameTarget};
use serde::Serialize;
use std::{error::Error, fmt};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlameDiagnostic {
    pub error: &'static str,
    pub error_code: &'static str,
    pub reason: BlameDiagnosticReason,
    pub message: &'static str,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Box<crate::MaterializationProgress>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness: Option<BlameDiagnosticFreshness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<BlameNextAction>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<BlameDiagnosticCandidate>,
    #[serde(skip_serializing_if = "is_false")]
    pub candidates_truncated: bool,
}

impl fmt::Display for BlameDiagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.error_code)
    }
}

impl Error for BlameDiagnostic {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlameDiagnosticFreshness {
    pub state: BlameFreshnessState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlameFreshnessState {
    StaleCommitted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlameNextAction {
    pub kind: BlameNextActionKind,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlameNextActionKind {
    CheckStatus,
    SearchCore,
    ImportAll,
}

/// Builds the action that imports all retained history before retrying blame.
#[must_use]
pub fn import_all() -> BlameNextAction {
    BlameNextAction {
        kind: BlameNextActionKind::ImportAll,
        argv: ["ctx", "import", "--all"].map(str::to_owned).to_vec(),
    }
}

/// Builds a diagnostic with the stable default fields for an execution result.
#[must_use]
pub fn new_diagnostic(
    code: &'static str,
    reason: BlameDiagnosticReason,
    message: &'static str,
    next_action: Option<BlameNextAction>,
) -> BlameDiagnostic {
    BlameDiagnostic {
        error: code,
        error_code: code,
        reason,
        message,
        retryable: false,
        progress: None,
        freshness: None,
        next_action,
        candidates: Vec::new(),
        candidates_truncated: false,
    }
}

/// Converts Core projection currentness into the public recovery diagnostic.
#[must_use]
pub fn projection_diagnostic(
    currentness: crate::CoreProjectionCurrentness,
) -> Option<BlameDiagnostic> {
    use BlameDiagnosticReason::*;
    let (code, reason, message) = match currentness {
        crate::CoreProjectionCurrentness::Current => return None,
        crate::CoreProjectionCurrentness::NotMaterialized => (
            "not_materialized",
            ProjectionAbsent,
            "Blame data has not been indexed yet.",
        ),
        crate::CoreProjectionCurrentness::Partial => (
            "partial",
            ProjectionPartial,
            "Blame indexing is incomplete.",
        ),
        crate::CoreProjectionCurrentness::Stale => (
            "stale_source",
            ProjectionStale,
            "Blame data is behind the current history.",
        ),
        crate::CoreProjectionCurrentness::NeedsRebuild => (
            "needs_rebuild",
            ProjectionIncompatible,
            "Blame data must be rebuilt for this version.",
        ),
    };
    Some(new_diagnostic(code, reason, message, Some(import_all())))
}

/// Builds the bounded search action used to recover an absent blame target.
#[must_use]
pub fn core_search_for(target: &BlameTarget) -> Option<BlameNextAction> {
    let term = safe_core_search_term(target)?;
    Some(BlameNextAction {
        kind: BlameNextActionKind::SearchCore,
        argv: vec![
            "ctx".into(),
            "search".into(),
            term.to_owned(),
            "--refresh".into(),
            "off".into(),
        ],
    })
}

/// Builds the same search action from a resolved target returned by the graph.
#[must_use]
pub fn core_search_for_resolved(target: &ResolvedBlameTarget) -> Option<BlameNextAction> {
    let target = match target {
        ResolvedBlameTarget::File {
            path,
            repository,
            requested_lines,
        } => BlameTarget::File {
            path: path.clone(),
            repository: Some(repository.display.clone()),
            lines: requested_lines.clone(),
        },
        ResolvedBlameTarget::Commit { commit, repository } => BlameTarget::Commit {
            oid: commit.display.clone(),
            repository: Some(repository.display.clone()),
        },
        ResolvedBlameTarget::PullRequest {
            selector,
            repository,
            ..
        } => BlameTarget::PullRequest {
            selector: selector.clone(),
            repository: Some(repository.display.clone()),
        },
    };
    core_search_for(&target)
}

fn safe_core_search_term(target: &BlameTarget) -> Option<&str> {
    match target {
        BlameTarget::File { path, .. } if safe_repository_relative_path(path) => Some(path),
        BlameTarget::Commit { oid, .. }
            if (4..=64).contains(&oid.len())
                && oid.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Some(oid)
        }
        BlameTarget::PullRequest { selector, .. } if target.validate().is_ok() => Some(selector),
        _ => None,
    }
}

fn safe_repository_relative_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let lowercase = path.to_ascii_lowercase();
    !path.is_empty()
        && path.len() <= crate::MAX_BLAME_TARGET_BYTES
        && path.trim() == path
        && !path.starts_with(['/', '\\', '~'])
        && !lowercase.starts_with("$home/")
        && !lowercase
            .strip_prefix('$')
            .is_some_and(|remainder| remainder.starts_with("{home}/"))
        && !lowercase.starts_with("%userprofile%/")
        && !lowercase.starts_with("%homepath%/")
        && !lowercase.starts_with("%homedrive%")
        && !lowercase.starts_with("file:")
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && !bytes.get(1).is_some_and(|byte| *byte == b':')
        && path
            .split('/')
            .all(|component| !component.is_empty() && !matches!(component, "." | ".."))
}

fn is_false(value: &bool) -> bool {
    !*value
}

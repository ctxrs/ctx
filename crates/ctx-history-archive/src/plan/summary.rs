use crate::ArchiveIdentity;
use ctx_history_index::ArchiveSelectionScopeCounts;
use serde::Serialize;

/// Counts describe selected local conversations before identical retained
/// original members from multiple import namespaces are coalesced on export.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ScopeCounts {
    pub matched_records: u64,
    pub retained_records: u64,
    pub records_before_window: u64,
    pub records_after_window: u64,
    pub untimed_records: u64,
    pub records_without_workspace: u64,
    pub records_outside_workspace: u64,
    pub records_with_other_workspaces: u64,
}

impl From<ArchiveSelectionScopeCounts> for ScopeCounts {
    fn from(counts: ArchiveSelectionScopeCounts) -> Self {
        Self {
            matched_records: counts.matched_records,
            retained_records: counts.retained_records,
            records_before_window: counts.records_before_window,
            records_after_window: counts.records_after_window,
            untimed_records: counts.untimed_records,
            records_without_workspace: counts.records_without_workspace,
            records_outside_workspace: counts.records_outside_workspace,
            records_with_other_workspaces: counts.records_with_other_workspaces,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportPreview {
    pub generation_id: String,
    pub identity: ArchiveIdentity,
    pub excluded_identities: Vec<ArchiveIdentity>,
    pub workspace: Option<String>,
    pub since_unix_ms: Option<i64>,
    pub until_unix_ms: Option<i64>,
    pub selection_complete: bool,
    pub selected_conversations: u64,
    pub member_bytes: u64,
    pub scope: ScopeCounts,
    pub conversations: Vec<ConversationPreview>,
    pub conversations_truncated: bool,
    pub next_after: Option<String>,
    #[serde(skip)]
    pub preview_limit: usize,
    #[serde(skip)]
    pub preview_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceValue {
    pub value: String,
    pub matches_workspace: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConversationPreview {
    pub core_session_digest: String,
    pub core_source_digest: String,
    pub member_bytes: u64,
    pub ctx_session_id: String,
    pub provider: String,
    pub provider_session_id: Option<String>,
    pub first_occurred_at_unix_ms: Option<i64>,
    pub last_occurred_at_unix_ms: Option<i64>,
    pub scope: ScopeCounts,
    pub workspace_values: Vec<WorkspaceValue>,
    pub workspace_values_truncated: bool,
    pub show_session_command: String,
}

impl ConversationPreview {
    pub(super) fn from_indexed(
        conversation: ctx_history_index::ArchivePreviewConversation,
        member_bytes: u64,
    ) -> Self {
        let ctx_session_id = conversation.session_id.as_uuid().to_string();
        Self {
            core_session_digest: conversation.session_digest_hex,
            core_source_digest: conversation.source_digest_hex,
            member_bytes,
            show_session_command: format!("ctx show session {ctx_session_id} --mode log"),
            ctx_session_id,
            provider: conversation.provider,
            provider_session_id: conversation.provider_session_id,
            first_occurred_at_unix_ms: conversation.first_occurred_at_unix_ms,
            last_occurred_at_unix_ms: conversation.last_occurred_at_unix_ms,
            scope: conversation.scope.into(),
            workspace_values: conversation
                .workspace_values
                .into_iter()
                .map(|(value, matches_workspace)| WorkspaceValue {
                    value,
                    matches_workspace,
                })
                .collect(),
            workspace_values_truncated: conversation.workspace_values_truncated,
        }
    }
}

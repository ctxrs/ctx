use super::*;

/// Default maximum number of sessions returned by one bounded session list.
pub const DEFAULT_SESSION_LIST_LIMIT: usize = 50;

/// Absolute maximum number of sessions returned by one bounded session list.
pub const MAX_SESSION_LIST_LIMIT: usize = 1_000;

/// Typed failures for bounded session listing over one pinned generation.
#[derive(Debug, thiserror::Error)]
pub enum SessionListError {
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error("session list limit {requested} is outside 1..={maximum}")]
    InvalidLimit { requested: usize, maximum: usize },
}

/// Filters applied when listing sessions from one immutable Core generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionListFilters {
    pub since_unix_ms: Option<i64>,
    pub provider: Option<String>,
    pub workspace: Option<String>,
    pub no_subagents: bool,
}

/// Summary metadata for one indexed session, ordered newest activity first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummaryRecord {
    pub session_id: StableEntityId,
    pub provider: String,
    pub provider_key: Option<String>,
    pub source_id: Option<String>,
    pub provider_session_id: Option<String>,
    pub parent_session_id: Option<StableEntityId>,
    pub root_session_id: Option<StableEntityId>,
    pub cwd: Option<String>,
    pub project: Option<String>,
    pub branch: Option<String>,
    pub started_at_unix_ms: Option<i64>,
    pub last_activity_at_unix_ms: Option<i64>,
    pub events: u64,
}

/// One bounded list of sessions from a single verified lexical generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListPage {
    pub generation_id: String,
    pub truncated: bool,
    pub sessions: Vec<SessionSummaryRecord>,
}

/// Exclusive deterministic position for one exact session in one generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEventCursor {
    pub(crate) generation_id: String,
    pub(crate) session_id: StableEntityId,
    pub(crate) after: SessionEventCoordinate,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) member_positions: BTreeMap<Uuid, SessionEventCoordinate>,
}

impl SessionEventCursor {
    pub fn new(
        generation_id: impl Into<String>,
        session_id: StableEntityId,
        after: SessionEventCoordinate,
    ) -> Self {
        Self {
            generation_id: generation_id.into(),
            session_id,
            after,
            member_positions: BTreeMap::new(),
        }
    }

    pub fn generation_id(&self) -> &str {
        &self.generation_id
    }

    pub fn session_id(&self) -> StableEntityId {
        self.session_id
    }

    pub fn after(&self) -> SessionEventCoordinate {
        self.after
    }
}

/// One deterministic bounded page of complete Core records for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreSessionEventPage {
    pub generation_id: String,
    pub session_id: StableEntityId,
    pub items: Vec<CoreEventRecord>,
    pub encoded_core_bytes: usize,
    pub content_bytes: usize,
    pub next_cursor: Option<SessionEventCursor>,
    /// Per-event continuation for merged sessions. Exact physical pages omit it.
    pub item_cursors: Vec<SessionEventCursor>,
    pub terminal: bool,
}

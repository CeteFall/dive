use crate::identity::WhaleId;
use crate::runtime::ProviderProtocol;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadId(pub Uuid);

impl ThreadId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ThreadId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnId(pub Uuid);

impl TurnId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for TurnId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub name: String,
    pub output: String,
    pub is_error: bool,
    /// Actual wall-clock execution time of this tool invocation in milliseconds (excluding
    /// queue/sibling wait time in multi-tool batches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// An image attached to a user message (standard base64 payload + MIME media type).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// MIME type such as `image/png`, `image/jpeg`, `image/webp`, `image/gif`.
    pub media_type: String,
    /// Standard base64-encoded image bytes (without a `data:...;base64,` prefix).
    pub data_base64: String,
    /// Optional display filename (e.g. `screenshot.png`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

impl ImageAttachment {
    /// Format as an RFC 2397 `data:<media_type>;base64,<data>` URL for OpenAI-compatible vision APIs.
    pub fn as_data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data_base64)
    }
}

/// A non-image file attached to a user message (PDF, Markdown, code, JSON, CSV, logs, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileAttachment {
    /// Display filename (e.g. `spec.pdf`, `trace.log`, `main.rs`).
    pub filename: String,
    /// MIME media type (e.g. `application/pdf`, `text/plain`, `application/json`).
    pub media_type: String,
    /// Standard base64-encoded file bytes (without a `data:...;base64,` prefix).
    pub data_base64: String,
    /// Raw byte length of the attached file.
    #[serde(default)]
    pub size_bytes: u64,
    /// Optional provider Files API identifier (e.g. OpenAI `file-...` or Anthropic `file_...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
}

impl FileAttachment {
    pub fn as_data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data_base64)
    }

    pub fn is_pdf(&self) -> bool {
        self.media_type.eq_ignore_ascii_case("application/pdf")
            || self.filename.to_ascii_lowercase().ends_with(".pdf")
    }

    pub fn is_text_like(&self) -> bool {
        let mt = self.media_type.to_ascii_lowercase();
        mt.starts_with("text/")
            || matches!(
                mt.as_str(),
                "application/json"
                    | "application/xml"
                    | "application/javascript"
                    | "application/typescript"
                    | "application/x-yaml"
                    | "application/yaml"
                    | "application/toml"
                    | "application/x-sh"
                    | "application/sql"
                    | "application/graphql"
                    | "application/ld+json"
            )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub cache_hit_tokens: u64,
    #[serde(default)]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRunStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Live & persisted status snapshot of a delegated subagent execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentActivity {
    pub subagent_id: String,
    pub child_thread_id: ThreadId,
    pub task: String,
    pub mode: String,
    #[serde(default)]
    pub background: bool,
    pub status: SubagentRunStatus,
    #[serde(default)]
    pub steps: usize,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Strategy describing how and why historical context was handed off between providers,
/// native sessions, forks, worktrees, or machines (aligned with T3 Code's ContextHandoff model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextHandoffStrategy {
    /// Full thread history since the latest context boundary handed off to a new provider/session.
    FullThread,
    /// Incremental delta since the target provider session last saw this thread (e.g. A → B → A).
    DeltaSinceLastSeen,
    /// Recovery handoff after an unrecoverable session error, resume/load failure, uncertain
    /// delivery, or context-budget exhaustion forced a fresh native session.
    RecoveryFallback,
    /// Portable context handoff inherited when forking a conversation into a new thread.
    ForkContext,
    /// Merge-back delta handoff summarizing a forked thread's changes back into its parent thread.
    ForkDelta,
    /// Imported conversation context from another machine/environment or external export.
    ImportedContext,
    /// Thread moved into an isolated Git worktree, re-anchoring provider sessions to the new cwd.
    WorktreeHandoff,
    /// Agent-proposed handoff (e.g. move thread to another environment/provider) awaiting user action.
    MoveProposal,
    /// Explicit fresh-session boundary (`/clear`); subsequent handoffs do not pull earlier history.
    FreshContext,
}

impl ContextHandoffStrategy {
    pub fn label(self) -> &'static str {
        match self {
            Self::FullThread => "Provider handoff",
            Self::DeltaSinceLastSeen => "Delta handoff",
            Self::RecoveryFallback => "Recovered context",
            Self::ForkContext => "Fork context",
            Self::ForkDelta => "Merge-back context",
            Self::ImportedContext => "Imported context",
            Self::WorktreeHandoff => "Worktree handoff",
            Self::MoveProposal => "Handoff proposal",
            Self::FreshContext => "Fresh session",
        }
    }

    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::FullThread => "full_thread_summary",
            Self::DeltaSinceLastSeen => "delta_since_target_last_seen",
            Self::RecoveryFallback => "recovery_fallback",
            Self::ForkContext => "fork_context",
            Self::ForkDelta => "fork_delta_summary",
            Self::ImportedContext => "manual_context",
            Self::WorktreeHandoff => "worktree_handoff",
            Self::MoveProposal => "move_proposal",
            Self::FreshContext => "fresh_context",
        }
    }
}

/// Two-phase delivery state tracked per native provider session so crashes or ambiguous errors
/// trigger clean fresh-session recovery instead of silent history loss or duplicate replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextHandoffDeliveryStatus {
    /// Written before dispatching a prompt; if observed later without completion, delivery is uncertain.
    #[default]
    Pending,
    /// Delivered inline prepended to the user prompt in the target native session.
    Inline,
    /// Injected via a native provider history-injection API.
    Injected,
    /// Replayed directly by Dive Core's native SQLite event-log harness.
    Native,
    /// Delivery failed before the prompt was accepted.
    Failed,
    /// Superseded by a newer fresh-session boundary or recovery handoff.
    Superseded,
}

/// Live streaming notification emitted when a context handoff is prepared or triggered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextHandoffNotice {
    pub handoff_id: Uuid,
    pub strategy: ContextHandoffStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_model: Option<String>,
    pub to_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub selected_items: usize,
    #[serde(default)]
    pub omitted_items: usize,
    #[serde(default)]
    pub covered_from_turn: u64,
    #[serde(default)]
    pub covered_to_turn: u64,
    pub summary: String,
}

/// Durable per-`(thread_id, provider_id)` session binding persisted in SQLite so Dive can
/// resume native ACP sessions across restarts, compute incremental deltas on A→B→A switches,
/// and automatically recover with a full-thread handoff whenever native resume fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSessionBinding {
    pub thread_id: ThreadId,
    pub provider_id: String,
    #[serde(default)]
    pub provider_protocol: ProviderProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    /// Highest SQLite `thread_events.seq` already delivered to or produced by this provider session.
    #[serde(default)]
    pub last_event_seq: i64,
    /// Highest 1-based user turn ordinal seen by this provider session.
    #[serde(default)]
    pub last_turn_ordinal: u64,
    #[serde(default)]
    pub delivery_status: ContextHandoffDeliveryStatus,
    /// Item IDs (e.g. `ev-12`) already delivered via handoff into `native_session_id`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_item_ids: Vec<String>,
    /// Item IDs omitted by budget during handoff into `native_session_id`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_item_ids: Vec<String>,
    /// Marked `true` when the native session failed or became unrecoverable and must be replaced.
    #[serde(default)]
    pub errored: bool,
    pub updated_at: DateTime<Utc>,
}

/// Timeline filter view for `thread_read` (mirroring T3 Code's `t3_thread_read`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadReadView {
    #[default]
    Messages,
    Activity,
}

/// One paged item returned by `thread_read` (supporting `item_id` + `text_offset` recovery).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadTimelineItem {
    pub position: usize,
    pub item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    #[serde(rename = "type")]
    pub item_type: String,
    pub role: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub text_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_text_offset: Option<usize>,
    pub timestamp: DateTime<Utc>,
}

/// Structured paginated timeline response returned by `thread_read` / `LocalIpcRequest::ReadThread`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReadResponse {
    pub thread: ThreadSummary,
    pub total_items: usize,
    pub items: Vec<ThreadTimelineItem>,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_position: Option<usize>,
    pub has_earlier: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier_position: Option<usize>,
}

/// Portable thread handoff export bundle used to move or import a thread across environments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadHandoffExport {
    pub source_thread_id: ThreadId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    pub events: Vec<ThreadEvent>,
    pub handoff_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_prompt: Option<String>,
    pub selected_items: usize,
    pub omitted_items: usize,
    pub omitted_item_ids: Vec<String>,
    pub exported_at: DateTime<Utc>,
}

/// Structured append-only event stream for a Thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThreadEvent {
    UserMessage {
        thread_id: ThreadId,
        turn_id: TurnId,
        author: WhaleId,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<FileAttachment>,
        timestamp: DateTime<Utc>,
    },
    AssistantMessage {
        thread_id: ThreadId,
        turn_id: TurnId,
        content: String,
        reasoning_summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
        timestamp: DateTime<Utc>,
    },
    ToolInvoked {
        thread_id: ThreadId,
        turn_id: TurnId,
        call: ToolCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        brief: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
        timestamp: DateTime<Utc>,
    },
    ToolCompleted {
        thread_id: ThreadId,
        turn_id: TurnId,
        result: ToolResult,
        timestamp: DateTime<Utc>,
    },
    /// Persisted context-compaction checkpoint so subsequent LLM steps start from a stable,
    /// prefix-cache-friendly summary while preserving full append-only audit history in SQLite.
    Compacted {
        thread_id: ThreadId,
        turn_id: TurnId,
        summary: String,
        compacted_events: usize,
        #[serde(default)]
        estimated_tokens_before: u64,
        #[serde(default)]
        estimated_tokens_after: u64,
        timestamp: DateTime<Utc>,
    },
    /// Lifecycle snapshot for a delegated subagent (ignored during LLM prompt replay so it
    /// never pollutes the parent KV context, while enabling UI status & transcript drill-down).
    SubagentUpdated {
        thread_id: ThreadId,
        activity: SubagentActivity,
        timestamp: DateTime<Utc>,
    },
    /// First-class persisted Context Handoff record emitted on provider switches, unrecoverable
    /// session recovery, fork/merge-back transfers, worktree moves, imports, and `/clear` boundaries.
    ContextHandoff {
        thread_id: ThreadId,
        turn_id: TurnId,
        handoff_id: Uuid,
        strategy: ContextHandoffStrategy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_model: Option<String>,
        to_provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_thread_id: Option<ThreadId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default)]
        selected_items: usize,
        #[serde(default)]
        omitted_items: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        omitted_item_ids: Vec<String>,
        #[serde(default)]
        covered_from_turn: u64,
        #[serde(default)]
        covered_to_turn: u64,
        #[serde(default)]
        delivery_status: ContextHandoffDeliveryStatus,
        summary: String,
        timestamp: DateTime<Utc>,
    },
}

/// Metadata describing a Git worktree discovered under a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitWorktreeInfo {
    /// Canonical path to the worktree directory on disk.
    pub path: String,
    /// Checked-out branch name (`None` when in detached HEAD state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Short or full commit SHA at `HEAD`.
    pub head_sha: String,
    /// `true` for the repository's primary checkout (never removable).
    #[serde(default)]
    pub is_main: bool,
    /// `true` when the worktree has uncommitted tracked or untracked changes.
    #[serde(default)]
    pub is_dirty: bool,
    /// `true` when the worktree lives inside Dive's managed worktrees directory.
    #[serde(default)]
    pub is_managed: bool,
}

/// Snapshot of a repository's Git branches and worktrees returned over local IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeListSnapshot {
    /// Canonical path to the primary repository root (main worktree).
    pub repo_root: String,
    /// Currently checked-out branch in the queried path, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_branch: Option<String>,
    /// Default branch detected for the repository (e.g. `origin/main` or `main`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// Candidate local and remote base refs for creating a new worktree.
    #[serde(default)]
    pub branches: Vec<String>,
    /// All registered Git worktrees (primary checkout first, followed by linked worktrees).
    #[serde(default)]
    pub worktrees: Vec<GitWorktreeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: ThreadId,
    pub title: String,
    /// Effective working directory executed by tools and terminals (either the project root
    /// for local sessions or the isolated Git worktree path for worktree sessions).
    pub worktree: Option<String>,
    /// Owning project / main repository root when `worktree` points to an isolated Git worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Git branch checked out for a worktree-backed session, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    /// `true` when this thread owns a Dive-managed isolated Git worktree.
    #[serde(default)]
    pub managed_worktree: bool,
    pub shared_in_ocean: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    /// Optional parent thread when this thread was forked from another conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<ThreadId>,
    /// Optional UTC timestamp until which this thread is snoozed (hidden in the Snoozed shelf,
    /// waking automatically back into Active once `snoozed_until <= now`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<DateTime<Utc>>,
    /// Most recent provider ID that executed a turn in this thread (from `provider_session_bindings`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_provider_id: Option<String>,
    /// Most recent model ID that executed a turn in this thread (from `provider_session_bindings`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ThreadSummary {
    /// Returns `true` while this thread is actively snoozed (not settled and wake time is in the future).
    pub fn is_snoozed(&self, now: DateTime<Utc>) -> bool {
        !self.archived && self.snoozed_until.is_some_and(|until| until > now)
    }

    /// Owning project root path for sidebar grouping, project badges, and thread counts.
    pub fn effective_project_root(&self) -> Option<&str> {
        self.project_root
            .as_deref()
            .or(self.worktree.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Returns `true` when this thread executes in an isolated Git worktree distinct from its
    /// owning project root (or is explicitly marked as a Dive-managed worktree).
    pub fn is_isolated_worktree(&self) -> bool {
        self.managed_worktree
            || match (self.project_root.as_deref(), self.worktree.as_deref()) {
                (Some(root), Some(wt)) => {
                    let r = root.trim();
                    let w = wt.trim();
                    !r.is_empty() && !w.is_empty() && r != w
                }
                _ => false,
            }
    }
}

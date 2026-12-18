use crate::identity::WhaleId;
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
    /// Optional UTC timestamp until which this thread is snoozed (hidden in the Snoozed shelf,
    /// waking automatically back into Active once `snoozed_until <= now`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<DateTime<Utc>>,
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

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: ThreadId,
    pub title: String,
    pub worktree: Option<String>,
    pub shared_in_ocean: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

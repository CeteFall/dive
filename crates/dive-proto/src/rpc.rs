use crate::capability::{ApprovalDecision, ApprovalRequest, CapabilityGrant, RolePreset};
use crate::environment::EnvironmentPairingBundle;
use crate::identity::{IslandEndpoint, OceanId, WhaleId, WhaleProfile};
use crate::presence::{PresenceEvent, WhaleActivity};
use crate::runtime::{ProviderProtocol, ReasoningEffort, RuntimeSettingsSnapshot, SandboxMode};
use crate::thread::{
    ContextHandoffNotice, FileAttachment, GitWorktreeInfo, ImageAttachment, ModelRole,
    SubagentActivity, ThreadEvent, ThreadHandoffExport, ThreadId, ThreadReadResponse,
    ThreadReadView, ThreadSummary, TokenUsage, ToolCall, ToolResult, WorktreeListSnapshot,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Application-layer protocol identifier for Dive RPC over Iroh QUIC.
pub const ALPN_RPC: &[u8] = b"/dive/rpc/1";

/// Dedicated ALPN for isolated Inference Pool requests.
pub const ALPN_INFERENCE: &[u8] = b"/dive/inference/1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceMessage {
    pub role: ModelRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Optional cryptographic or session thinking signature returned by Anthropic / DeepSeek
    /// Messages APIs so thinking blocks can be faithfully passed back across multi-step tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

impl InferenceMessage {
    pub fn text(role: ModelRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            images: vec![],
            files: vec![],
            reasoning_content: None,
            reasoning_signature: None,
            tool_call_id: None,
            tool_calls: vec![],
            is_error: false,
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            role: ModelRole::Tool,
            content: content.into(),
            images: vec![],
            files: vec![],
            reasoning_content: None,
            reasoning_signature: None,
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: vec![],
            is_error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceRequest {
    pub model: String,
    pub messages: Vec<InferenceMessage>,
    pub enable_reasoning: bool,
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceResponse {
    pub model: String,
    pub content: String,
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_signature: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_cache_hit_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum RpcRequest {
    Ping,
    GetProfile,
    ListThreads,
    GetThreadEvents {
        thread_id: ThreadId,
    },
    SubmitThreadPrompt {
        thread_id: ThreadId,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<FileAttachment>,
    },
    RunInference {
        request: InferenceRequest,
    },
    PublishPresence {
        event: PresenceEvent,
    },
    AddIsland {
        ocean_id: OceanId,
        island: IslandEndpoint,
    },
    /// Execute a full control-plane IPC command remotely over E2E-encrypted Ocean P2P QUIC
    /// (requires `Capability::Delegate` in the host's zero-trust `PolicyGate`).
    Control {
        request: Box<LocalIpcRequest>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum RpcResponse {
    Pong,
    Profile(WhaleProfile),
    Threads(Vec<ThreadSummary>),
    ThreadEvents(Vec<ThreadEvent>),
    ThreadRead(ThreadReadResponse),
    ThreadHandoffExported(ThreadHandoffExport),
    Inference(InferenceResponse),
    Control(Box<LocalIpcResponse>),
    Ack,
    Error(RpcError),
}

/// Local control-plane RPC exchanged between `dive-cli` / `dive-ui` and the local `dive-server`
/// daemon over Unix domain socket / loopback IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LocalIpcRequest {
    /// Authenticate a remote TCP / SSH tunnel control-plane connection before sending commands.
    /// Over local Unix domain socket, treated as a no-op `LocalIpcResponse::Ok`.
    Authenticate {
        token: String,
    },
    /// Lightweight zero-store health probe for multi-route latency measurement.
    Ping,
    Status,
    /// Retrieve this daemon's remote pairing bundle (multi-route addresses + token + WhaleId).
    GetRemotePairingInfo,
    ListThreads,
    GetThreadEvents {
        thread_id: ThreadId,
    },
    CreateThread {
        title: String,
        worktree: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_branch: Option<String>,
        #[serde(default)]
        managed_worktree: bool,
        /// When `true`, atomically provision a fresh Dive-managed Git worktree under
        /// `project_root` (or `worktree`) before persisting the new thread.
        #[serde(default)]
        create_worktree: bool,
        /// Optional base Git ref (e.g. `origin/main`, `main`, `HEAD`) used when `create_worktree` is `true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        shared_in_ocean: bool,
    },
    RenameThread {
        thread_id: ThreadId,
        title: String,
    },
    GenerateThreadTitle {
        thread_id: ThreadId,
    },
    SetThreadPinned {
        thread_id: ThreadId,
        pinned: bool,
    },
    SetThreadArchived {
        thread_id: ThreadId,
        archived: bool,
    },
    SetThreadSnoozed {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snoozed_until: Option<chrono::DateTime<chrono::Utc>>,
    },
    SetThreadShared {
        thread_id: ThreadId,
        shared_in_ocean: bool,
    },
    DuplicateThread {
        thread_id: ThreadId,
    },
    /// Fork a thread into a new child thread (with `parent_thread_id` lineage and fresh provider
    /// session bindings so the next turn automatically receives portable fork context).
    ForkThread {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        up_to_event_index: Option<usize>,
    },
    /// Merge a forked child thread's delta back into its parent (or explicit `target_thread_id`)
    /// by recording a `ForkDelta` context handoff event.
    MergeBackThread {
        source_thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_thread_id: Option<ThreadId>,
    },
    /// Insert a `FreshContext` (`/clear`) context boundary and evict live ACP sessions for the thread.
    ClearThreadContext {
        thread_id: ThreadId,
    },
    /// Paginated timeline reader mirroring T3 Code's `t3_thread_read` (used by CLI and omitted-item recovery).
    ReadThread {
        thread_id: ThreadId,
        #[serde(default)]
        view: ThreadReadView,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_position: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_position: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_chars_per_item: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_offset: Option<usize>,
    },
    /// Export a thread into a portable context handoff bundle for cross-machine or cross-daemon move.
    ExportThreadHandoff {
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continuation_prompt: Option<String>,
    },
    /// Import a portable thread handoff bundle into this daemon as a new thread.
    ImportThread {
        export: ThreadHandoffExport,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_label: Option<String>,
    },
    DeleteThread {
        thread_id: ThreadId,
        /// When `true` and this thread owns a Dive-managed worktree unreferenced by other threads,
        /// remove the worktree directory and branch before deleting the thread record.
        #[serde(default)]
        remove_worktree: bool,
    },
    SendPrompt {
        thread_id: ThreadId,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<FileAttachment>,
    },
    SendPromptStream {
        thread_id: ThreadId,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<FileAttachment>,
    },
    CancelSubagent {
        thread_id: ThreadId,
        subagent_id: String,
    },
    GrantPeer {
        peer: WhaleId,
        role: RolePreset,
        allowed_repos: Vec<String>,
        require_host_approval: bool,
    },
    RevokePeer {
        peer: WhaleId,
    },
    ListPeers,
    ListPresence,
    UpdateActivity {
        activity: WhaleActivity,
        status_line: Option<String>,
    },
    ConfigureLlm {
        base_url: String,
        api_key: String,
        model: String,
    },
    GetLlmConfig,
    GetRuntimeSettings,
    SelectProvider {
        provider_id: String,
        model: Option<String>,
    },
    SelectModel {
        model: String,
    },
    SetReasoningEffort {
        effort: ReasoningEffort,
    },
    SetSandboxMode {
        mode: SandboxMode,
    },
    UpsertProvider {
        id: String,
        name: String,
        #[serde(default)]
        protocol: ProviderProtocol,
        base_url: String,
        api_key: Option<String>,
        models: Vec<String>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        model_protocols: std::collections::BTreeMap<String, ProviderProtocol>,
        #[serde(default)]
        preset_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_output_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        acp_command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        acp_args: Vec<String>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        acp_env: std::collections::BTreeMap<String, String>,
        make_active: bool,
    },
    DeleteProvider {
        id: String,
    },
    FetchProviderModels {
        #[serde(default)]
        provider_id: Option<String>,
        #[serde(default)]
        protocol: ProviderProtocol,
        base_url: String,
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        acp_command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        acp_args: Vec<String>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        acp_env: std::collections::BTreeMap<String, String>,
    },
    SelectProject {
        /// `None` switches to "No Project" mode.
        project_id: Option<String>,
    },
    AddProject {
        path: String,
        name: Option<String>,
        make_active: bool,
    },
    RemoveProject {
        id: String,
    },
    ListWorktrees {
        project_path: String,
    },
    CreateWorktree {
        project_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
    },
    RemoveWorktree {
        project_path: String,
        worktree_path: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        delete_branch: bool,
    },
    PruneWorktrees {
        project_path: String,
    },
    ListApprovals,
    DecideApproval {
        approval_id: Uuid,
        decision: ApprovalDecision,
    },
    DialRemote {
        peer: WhaleId,
        islands: Vec<IslandEndpoint>,
        request: RpcRequest,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum TurnStreamChunk {
    StepStarted { step: usize },
    ReasoningDelta(String),
    ContentDelta(String),
    ToolInvoked(ToolCall),
    ToolCompleted(ToolResult),
    Usage(TokenUsage),
    SubagentUpdated(SubagentActivity),
    ContextHandoff(ContextHandoffNotice),
    TitleGenerating,
    TitleUpdated(ThreadSummary),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
pub enum LocalIpcResponse {
    Pong,
    Status {
        profile: WhaleProfile,
        islands: Vec<IslandEndpoint>,
        direct_addrs: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_listen_addr: Option<String>,
    },
    RemotePairingInfo(EnvironmentPairingBundle),
    Threads(Vec<ThreadSummary>),
    ThreadCreated(ThreadSummary),
    ThreadUpdated(ThreadSummary),
    ThreadEvents(Vec<ThreadEvent>),
    ThreadRead(ThreadReadResponse),
    ThreadHandoffExported(ThreadHandoffExport),
    StreamChunk {
        thread_id: ThreadId,
        chunk: TurnStreamChunk,
    },
    TurnCompleted {
        thread_id: ThreadId,
        answer: String,
    },
    SubagentCancelled {
        subagent_id: String,
        cancelled: bool,
    },
    Peers(Vec<CapabilityGrant>),
    Presence(Vec<PresenceEvent>),
    LlmConfig {
        base_url: String,
        model: String,
        has_api_key: bool,
    },
    RuntimeSettings(RuntimeSettingsSnapshot),
    ProviderModels(Vec<String>),
    Worktrees(WorktreeListSnapshot),
    WorktreeCreated(GitWorktreeInfo),
    Approvals(Vec<(ApprovalRequest, ApprovalDecision)>),
    RemoteResponse(RpcResponse),
    Ok,
    Error(RpcError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::WhaleId;

    #[test]
    fn rpc_roundtrip_serialization() {
        let req = RpcRequest::RunInference {
            request: InferenceRequest {
                model: "deepseek-reasoner".into(),
                messages: vec![InferenceMessage::text(
                    ModelRole::User,
                    "Explain Ocean mesh",
                )],
                enable_reasoning: true,
                max_tokens: Some(1024),
            },
        };
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: RpcRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(req, decoded);

        let whale = WhaleId::from_public_key_bytes(&[7u8; 32]);
        assert_eq!(whale.as_bytes_32().unwrap(), [7u8; 32]);
    }
}

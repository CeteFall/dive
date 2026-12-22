pub mod capability;
pub mod environment;
pub mod identity;
pub mod presence;
pub mod rpc;
pub mod runtime;
pub mod thread;

pub use capability::{ApprovalDecision, ApprovalRequest, Capability, CapabilityGrant, RolePreset};
pub use environment::{
    DEFAULT_REMOTE_PORT, ENVIRONMENT_PAIRING_SCHEME, EnvironmentConfig, EnvironmentPairingBundle,
    EnvironmentRoute, LOCAL_ENVIRONMENT_ID, RouteKind, normalize_tcp_address,
};
pub use identity::{IslandEndpoint, OceanId, OceanInvite, WhaleId, WhaleProfile};
pub use presence::{OceanSplashEvent, PresenceEvent, WhaleActivity};
pub use rpc::{
    ALPN_INFERENCE, ALPN_RPC, InferenceMessage, InferenceRequest, InferenceResponse,
    LocalIpcRequest, LocalIpcResponse, RpcError, RpcRequest, RpcResponse, TurnStreamChunk,
};
pub use runtime::{
    ProjectEntry, ProviderCategory, ProviderPreset, ProviderProfile, ProviderProtocol,
    ReasoningEffort, RuntimeSettingsSnapshot, SandboxMode, builtin_provider_presets,
    default_model_context_window, find_provider_preset, is_same_family_model_switch, model_family,
    parse_token_count_shorthand, requires_context_handoff, split_cli_args,
};
pub use thread::{
    ContextHandoffDeliveryStatus, ContextHandoffNotice, ContextHandoffStrategy, FileAttachment,
    GitWorktreeInfo, ImageAttachment, ModelRole, ProviderSessionBinding, SubagentActivity,
    SubagentRunStatus, ThreadEvent, ThreadHandoffExport, ThreadId, ThreadReadResponse,
    ThreadReadView, ThreadSummary, ThreadTimelineItem, TokenUsage, ToolCall, ToolResult, TurnId,
    WorktreeListSnapshot,
};

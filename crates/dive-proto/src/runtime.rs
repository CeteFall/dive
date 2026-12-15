use serde::{Deserialize, Serialize};

/// Reasoning depth / effort level requested from the model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Off,
    Low,
    #[default]
    Medium,
    High,
    Max,
}

impl ReasoningEffort {
    pub fn as_api_str(self) -> Option<&'static str> {
        match self {
            ReasoningEffort::Off => None,
            ReasoningEffort::Low => Some("low"),
            ReasoningEffort::Medium => Some("medium"),
            ReasoningEffort::High | ReasoningEffort::Max => Some("high"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ReasoningEffort::Off => "Off",
            ReasoningEffort::Low => "Low",
            ReasoningEffort::Medium => "Medium",
            ReasoningEffort::High => "High",
            ReasoningEffort::Max => "Max",
        }
    }

    pub const ALL: [ReasoningEffort; 5] = [
        ReasoningEffort::Off,
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::Max,
    ];
}

/// Execution isolation policy for local harness tools and commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// Read-only inspection: allows reading files & listing directories, blocks writes and shell commands.
    ReadOnly,
    /// Strict worktree sandbox (default): confines paths to active worktree and scrubs host secrets.
    #[default]
    WorktreeOnly,
    /// Unrestricted host access: allows paths outside worktree and full host environment/commands.
    FullAccess,
}

impl SandboxMode {
    pub fn label(self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "Read-only",
            SandboxMode::WorktreeOnly => "Worktree",
            SandboxMode::FullAccess => "Full Access",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "Inspect files only; blocks writes and shell execution.",
            SandboxMode::WorktreeOnly => {
                "Confined to active worktree with host API keys and SSH env scrubbed."
            }
            SandboxMode::FullAccess => {
                "Unrestricted host filesystem and command execution without env scrubbing."
            }
        }
    }

    pub const ALL: [SandboxMode; 3] = [
        SandboxMode::ReadOnly,
        SandboxMode::WorktreeOnly,
        SandboxMode::FullAccess,
    ];
}

/// Public (secret-free) view of a configured model provider exposed over local IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub has_api_key: bool,
    pub models: Vec<String>,
}

/// A registered local workspace project directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

/// Complete runtime execution & model settings snapshot synced between `dive-server` and `dive-ui`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSettingsSnapshot {
    pub providers: Vec<ProviderProfile>,
    pub active_provider_id: String,
    pub active_model: String,
    pub reasoning_effort: ReasoningEffort,
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub projects: Vec<ProjectEntry>,
    /// Active project ID; `None` represents "No Project" mode (project-free chat).
    #[serde(default)]
    pub active_project_id: Option<String>,
}

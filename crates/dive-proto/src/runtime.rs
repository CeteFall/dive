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

/// Wire API dialect spoken by a configured model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    /// OpenAI Chat Completions compatible (`/chat/completions`, Bearer auth).
    /// Covers DeepSeek, OpenAI, Gemini OpenAI-compat, OpenRouter, xAI, Groq,
    /// Moonshot, Zhipu, Qwen DashScope, SiliconFlow, Ollama, LM Studio, vLLM, and custom gateways.
    #[default]
    OpenAiCompatible,
    /// Anthropic Messages API (`/messages`, `x-api-key` + `anthropic-version` headers).
    Anthropic,
}

impl ProviderProtocol {
    pub fn label(self) -> &'static str {
        match self {
            ProviderProtocol::OpenAiCompatible => "OpenAI Compatible",
            ProviderProtocol::Anthropic => "Anthropic Messages",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            ProviderProtocol::OpenAiCompatible => "OpenAI API",
            ProviderProtocol::Anthropic => "Anthropic API",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ProviderProtocol::OpenAiCompatible => {
                "POST /chat/completions with Bearer auth (DeepSeek, OpenAI, OpenRouter, Ollama, vLLM, etc.)."
            }
            ProviderProtocol::Anthropic => {
                "POST /messages with x-api-key header and native extended thinking blocks."
            }
        }
    }

    pub const ALL: [ProviderProtocol; 2] = [
        ProviderProtocol::OpenAiCompatible,
        ProviderProtocol::Anthropic,
    ];
}

/// Grouping category for built-in common provider presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCategory {
    Cloud,
    Gateway,
    Local,
}

impl ProviderCategory {
    pub fn label(self) -> &'static str {
        match self {
            ProviderCategory::Cloud => "Cloud APIs",
            ProviderCategory::Gateway => "Gateways & Fast",
            ProviderCategory::Local => "Local / Self-Hosted",
        }
    }

    pub const ALL: [ProviderCategory; 3] = [
        ProviderCategory::Cloud,
        ProviderCategory::Gateway,
        ProviderCategory::Local,
    ];
}

/// Built-in metadata template for a commonly used model provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPreset {
    pub id: String,
    pub name: String,
    pub description: String,
    pub category: ProviderCategory,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_var: Option<String>,
    pub requires_api_key: bool,
    pub default_models: Vec<String>,
    pub api_key_placeholder: String,
}

/// Curated catalog of commonly used model providers (cloud, gateways, and local runtimes).
pub fn builtin_provider_presets() -> Vec<ProviderPreset> {
    vec![
        ProviderPreset {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            description: "DeepSeek R1 & V3 native reasoning API".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.deepseek.com/v1".into(),
            env_var: Some("DEEPSEEK_API_KEY".into()),
            requires_api_key: true,
            default_models: vec!["deepseek-reasoner".into(), "deepseek-chat".into()],
            api_key_placeholder: "sk-... (or set DEEPSEEK_API_KEY)".into(),
        },
        ProviderPreset {
            id: "openai".into(),
            name: "OpenAI".into(),
            description: "GPT & o-series reasoning models".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.openai.com/v1".into(),
            env_var: Some("OPENAI_API_KEY".into()),
            requires_api_key: true,
            default_models: vec![
                "gpt-5".into(),
                "gpt-4.1".into(),
                "o4-mini".into(),
                "o3".into(),
            ],
            api_key_placeholder: "sk-... (or set OPENAI_API_KEY)".into(),
        },
        ProviderPreset {
            id: "anthropic".into(),
            name: "Anthropic".into(),
            description: "Claude Messages API with extended thinking".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(),
            env_var: Some("ANTHROPIC_API_KEY".into()),
            requires_api_key: true,
            default_models: vec![
                "claude-sonnet-4-5".into(),
                "claude-opus-4-1".into(),
                "claude-haiku-4-5".into(),
            ],
            api_key_placeholder: "sk-ant-... (or set ANTHROPIC_API_KEY)".into(),
        },
        ProviderPreset {
            id: "gemini".into(),
            name: "Google Gemini".into(),
            description: "Gemini 2.5 via OpenAI-compatible endpoint".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            env_var: Some("GEMINI_API_KEY".into()),
            requires_api_key: true,
            default_models: vec!["gemini-2.5-pro".into(), "gemini-2.5-flash".into()],
            api_key_placeholder: "AIza... (or set GEMINI_API_KEY)".into(),
        },
        ProviderPreset {
            id: "xai".into(),
            name: "xAI (Grok)".into(),
            description: "Grok frontier & reasoning models".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.x.ai/v1".into(),
            env_var: Some("XAI_API_KEY".into()),
            requires_api_key: true,
            default_models: vec!["grok-3".into(), "grok-3-mini".into()],
            api_key_placeholder: "xai-... (or set XAI_API_KEY)".into(),
        },
        ProviderPreset {
            id: "moonshot".into(),
            name: "Moonshot (Kimi)".into(),
            description: "Kimi K2 coding & long-context models".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.moonshot.ai/v1".into(),
            env_var: Some("MOONSHOT_API_KEY".into()),
            requires_api_key: true,
            default_models: vec![
                "kimi-k2-thinking".into(),
                "kimi-k2-0905-preview".into(),
                "moonshot-v1-128k".into(),
            ],
            api_key_placeholder: "sk-... (or set MOONSHOT_API_KEY)".into(),
        },
        ProviderPreset {
            id: "zhipu".into(),
            name: "Zhipu (GLM)".into(),
            description: "Zhipu BigModel GLM coding series".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
            env_var: Some("ZHIPU_API_KEY".into()),
            requires_api_key: true,
            default_models: vec!["glm-4.5".into(), "glm-4.5-air".into()],
            api_key_placeholder: "API key (or set ZHIPU_API_KEY)".into(),
        },
        ProviderPreset {
            id: "dashscope".into(),
            name: "Qwen (DashScope)".into(),
            description: "Alibaba Cloud Qwen3-Coder & QwQ models".into(),
            category: ProviderCategory::Cloud,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            env_var: Some("DASHSCOPE_API_KEY".into()),
            requires_api_key: true,
            default_models: vec![
                "qwen3-coder-plus".into(),
                "qwq-plus".into(),
                "qwen-max".into(),
            ],
            api_key_placeholder: "sk-... (or set DASHSCOPE_API_KEY)".into(),
        },
        ProviderPreset {
            id: "openrouter".into(),
            name: "OpenRouter".into(),
            description: "Unified router across 300+ models".into(),
            category: ProviderCategory::Gateway,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://openrouter.ai/api/v1".into(),
            env_var: Some("OPENROUTER_API_KEY".into()),
            requires_api_key: true,
            default_models: vec![
                "deepseek/deepseek-r1".into(),
                "anthropic/claude-sonnet-4.5".into(),
                "openai/gpt-4.1".into(),
                "google/gemini-2.5-pro".into(),
            ],
            api_key_placeholder: "sk-or-... (or set OPENROUTER_API_KEY)".into(),
        },
        ProviderPreset {
            id: "groq".into(),
            name: "Groq".into(),
            description: "Ultra-low-latency LPU inference".into(),
            category: ProviderCategory::Gateway,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.groq.com/openai/v1".into(),
            env_var: Some("GROQ_API_KEY".into()),
            requires_api_key: true,
            default_models: vec![
                "llama-3.3-70b-versatile".into(),
                "qwen-qwq-32b".into(),
                "deepseek-r1-distill-llama-70b".into(),
            ],
            api_key_placeholder: "gsk_... (or set GROQ_API_KEY)".into(),
        },
        ProviderPreset {
            id: "siliconflow".into(),
            name: "SiliconFlow".into(),
            description: "Hosted open-weight DeepSeek & Qwen".into(),
            category: ProviderCategory::Gateway,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.siliconflow.cn/v1".into(),
            env_var: Some("SILICONFLOW_API_KEY".into()),
            requires_api_key: true,
            default_models: vec![
                "deepseek-ai/DeepSeek-R1".into(),
                "deepseek-ai/DeepSeek-V3".into(),
                "Qwen/Qwen2.5-Coder-32B-Instruct".into(),
            ],
            api_key_placeholder: "sk-... (or set SILICONFLOW_API_KEY)".into(),
        },
        ProviderPreset {
            id: "ollama".into(),
            name: "Ollama (Local)".into(),
            description: "Local Ollama OpenAI-compatible server".into(),
            category: ProviderCategory::Local,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://127.0.0.1:11434/v1".into(),
            env_var: None,
            requires_api_key: false,
            default_models: vec![
                "deepseek-r1:14b".into(),
                "qwen2.5-coder:14b".into(),
                "llama3.3".into(),
            ],
            api_key_placeholder: "Optional (Ollama usually needs no API key)".into(),
        },
        ProviderPreset {
            id: "lmstudio".into(),
            name: "LM Studio (Local)".into(),
            description: "Local LM Studio OpenAI-compatible server".into(),
            category: ProviderCategory::Local,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://127.0.0.1:1234/v1".into(),
            env_var: None,
            requires_api_key: false,
            default_models: vec!["local-model".into()],
            api_key_placeholder: "Optional (LM Studio needs no API key)".into(),
        },
        ProviderPreset {
            id: "vllm".into(),
            name: "vLLM / SGLang".into(),
            description: "Self-hosted GPU cluster OpenAI server".into(),
            category: ProviderCategory::Local,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://127.0.0.1:8000/v1".into(),
            env_var: None,
            requires_api_key: false,
            default_models: vec!["deepseek-ai/DeepSeek-R1-Distill-Qwen-32B".into()],
            api_key_placeholder: "Optional bearer token (if configured on server)".into(),
        },
        ProviderPreset {
            id: "litellm".into(),
            name: "LiteLLM Proxy".into(),
            description: "Self-hosted LiteLLM OpenAI-compatible gateway".into(),
            category: ProviderCategory::Local,
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://127.0.0.1:4000/v1".into(),
            env_var: Some("LITELLM_API_KEY".into()),
            requires_api_key: false,
            default_models: vec!["deepseek-reasoner".into()],
            api_key_placeholder: "sk-... (optional virtual key / LITELLM_API_KEY)".into(),
        },
    ]
}

/// Look up a built-in provider preset by its canonical ID (case-insensitive).
pub fn find_provider_preset(id: &str) -> Option<ProviderPreset> {
    let needle = id.trim().to_ascii_lowercase();
    builtin_provider_presets()
        .into_iter()
        .find(|p| p.id == needle)
}

/// Public (secret-free) view of a configured model provider exposed over local IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub has_api_key: bool,
    pub models: Vec<String>,
    /// Canonical preset ID when created from a built-in preset; `None` for custom providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn builtin_presets_are_unique_and_well_formed() {
        let presets = builtin_provider_presets();
        assert!(presets.len() >= 10);
        let mut ids = HashSet::new();
        for p in &presets {
            assert!(ids.insert(p.id.clone()), "duplicate preset id: {}", p.id);
            assert!(!p.name.trim().is_empty());
            assert!(
                p.base_url.starts_with("http://") || p.base_url.starts_with("https://"),
                "invalid base_url for {}: {}",
                p.id,
                p.base_url
            );
            assert!(
                !p.default_models.is_empty(),
                "preset {} missing default models",
                p.id
            );
        }
        let anthropic = find_provider_preset("Anthropic").unwrap();
        assert_eq!(anthropic.protocol, ProviderProtocol::Anthropic);
        let openai = find_provider_preset("openai").unwrap();
        assert_eq!(openai.protocol, ProviderProtocol::OpenAiCompatible);
    }

    #[test]
    fn provider_profile_deserializes_legacy_json_without_protocol() {
        let raw = r#"{
            "id": "deepseek",
            "name": "DeepSeek",
            "base_url": "https://api.deepseek.com/v1",
            "has_api_key": true,
            "models": ["deepseek-reasoner"]
        }"#;
        let profile: ProviderProfile = serde_json::from_str(raw).unwrap();
        assert_eq!(profile.protocol, ProviderProtocol::OpenAiCompatible);
        assert_eq!(profile.preset_id, None);
    }
}

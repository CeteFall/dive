use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
    /// OpenAI Responses API (`/responses`, Bearer auth, encrypted reasoning replay, `prompt_cache_key`).
    OpenAiResponses,
    /// Anthropic Messages API (`/messages`, `x-api-key` + `anthropic-version` headers).
    Anthropic,
    /// Agent Client Protocol (ACP v1) over stdio JSON-RPC 2.0.
    /// Connects Dive to external coding harnesses (agy, pi, opencode, codex, claude, custom).
    Acp,
}

impl ProviderProtocol {
    pub fn label(self) -> &'static str {
        match self {
            ProviderProtocol::OpenAiCompatible => "OpenAI Compatible",
            ProviderProtocol::OpenAiResponses => "OpenAI Responses",
            ProviderProtocol::Anthropic => "Anthropic Messages",
            ProviderProtocol::Acp => "ACP Agent",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            ProviderProtocol::OpenAiCompatible => "OpenAI API",
            ProviderProtocol::OpenAiResponses => "Responses API",
            ProviderProtocol::Anthropic => "Anthropic API",
            ProviderProtocol::Acp => "ACP",
        }
    }

    pub fn compact_label(self) -> &'static str {
        match self {
            ProviderProtocol::OpenAiCompatible => "Chat",
            ProviderProtocol::OpenAiResponses => "Responses",
            ProviderProtocol::Anthropic => "Anthropic",
            ProviderProtocol::Acp => "ACP",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ProviderProtocol::OpenAiCompatible => {
                "POST /chat/completions with Bearer auth (DeepSeek, OpenAI, OpenRouter, Ollama, vLLM, etc.)."
            }
            ProviderProtocol::OpenAiResponses => {
                "POST /responses with Bearer auth, encrypted reasoning replay, prompt_cache_key, and native streaming."
            }
            ProviderProtocol::Anthropic => {
                "POST /messages with x-api-key header and native extended thinking blocks."
            }
            ProviderProtocol::Acp => {
                "Agent Client Protocol (ACP v1) over stdio JSON-RPC 2.0 (agy, pi, opencode, codex, claude, or any custom harness)."
            }
        }
    }

    pub fn is_acp(self) -> bool {
        matches!(self, ProviderProtocol::Acp)
    }

    pub fn is_responses(self) -> bool {
        matches!(self, ProviderProtocol::OpenAiResponses)
    }

    pub const ALL: [ProviderProtocol; 4] = [
        ProviderProtocol::OpenAiCompatible,
        ProviderProtocol::OpenAiResponses,
        ProviderProtocol::Anthropic,
        ProviderProtocol::Acp,
    ];

    pub const HTTP_PROTOCOLS: [ProviderProtocol; 3] = [
        ProviderProtocol::OpenAiCompatible,
        ProviderProtocol::OpenAiResponses,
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
    Acp,
}

impl ProviderCategory {
    pub fn label(self) -> &'static str {
        match self {
            ProviderCategory::Cloud => "Cloud APIs",
            ProviderCategory::Gateway => "Gateways & Fast",
            ProviderCategory::Local => "Local / Self-Hosted",
            ProviderCategory::Acp => "ACP Harnesses",
        }
    }

    pub const ALL: [ProviderCategory; 4] = [
        ProviderCategory::Cloud,
        ProviderCategory::Gateway,
        ProviderCategory::Local,
        ProviderCategory::Acp,
    ];
}

/// Built-in metadata template for a commonly used model provider or ACP harness.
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
    /// Executable command for ACP harness presets (`protocol == ProviderProtocol::Acp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_command: Option<String>,
    /// Default CLI arguments passed when launching an ACP harness subprocess.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acp_args: Vec<String>,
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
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
            acp_command: None,
            acp_args: vec![],
        },
        // ── Built-in ACP External Harnesses ─────────────────────────────────
        ProviderPreset {
            id: "agy".into(),
            name: "Antigravity (ACP)".into(),
            description: "Google Antigravity CLI over ACP (`agy acp`)".into(),
            category: ProviderCategory::Acp,
            protocol: ProviderProtocol::Acp,
            base_url: "acp://agy".into(),
            env_var: None,
            requires_api_key: false,
            default_models: vec!["default".into()],
            api_key_placeholder: "Uses local `agy` authentication".into(),
            acp_command: Some("agy".into()),
            acp_args: vec!["acp".into()],
        },
        ProviderPreset {
            id: "pi".into(),
            name: "Pi (ACP)".into(),
            description: "Pi coding agent via ACP adapter (`pi-acp` or `npx -y @spacering/pi-acp`)".into(),
            category: ProviderCategory::Acp,
            protocol: ProviderProtocol::Acp,
            base_url: "acp://pi-acp".into(),
            env_var: None,
            requires_api_key: false,
            default_models: vec!["default".into()],
            api_key_placeholder: "Uses local Pi configuration".into(),
            acp_command: Some("pi-acp".into()),
            acp_args: vec![],
        },
        ProviderPreset {
            id: "opencode".into(),
            name: "OpenCode (ACP)".into(),
            description: "OpenCode native stdio ACP server (`opencode acp`)".into(),
            category: ProviderCategory::Acp,
            protocol: ProviderProtocol::Acp,
            base_url: "acp://opencode".into(),
            env_var: None,
            requires_api_key: false,
            default_models: vec!["default".into()],
            api_key_placeholder: "Uses local OpenCode provider config".into(),
            acp_command: Some("opencode".into()),
            acp_args: vec!["acp".into()],
        },
        ProviderPreset {
            id: "codex".into(),
            name: "Codex (ACP)".into(),
            description: "OpenAI Codex via ACP (`codex-acp` or `npx -y @agentclientprotocol/codex-acp`)".into(),
            category: ProviderCategory::Acp,
            protocol: ProviderProtocol::Acp,
            base_url: "acp://codex-acp".into(),
            env_var: Some("OPENAI_API_KEY".into()),
            requires_api_key: false,
            default_models: vec!["default".into()],
            api_key_placeholder: "Uses Codex CLI auth or OPENAI_API_KEY".into(),
            acp_command: Some("codex-acp".into()),
            acp_args: vec![],
        },
        ProviderPreset {
            id: "claude".into(),
            name: "Claude Code (ACP)".into(),
            description: "Claude Code via ACP (`claude-code-acp` or `npx -y @zed-industries/claude-code-acp`)".into(),
            category: ProviderCategory::Acp,
            protocol: ProviderProtocol::Acp,
            base_url: "acp://claude-code-acp".into(),
            env_var: Some("ANTHROPIC_API_KEY".into()),
            requires_api_key: false,
            default_models: vec!["default".into()],
            api_key_placeholder: "Uses Claude Code login or ANTHROPIC_API_KEY".into(),
            acp_command: Some("claude-code-acp".into()),
            acp_args: vec![],
        },
        ProviderPreset {
            id: "gemini-acp".into(),
            name: "Gemini CLI (ACP)".into(),
            description: "Google Gemini CLI over ACP (`gemini --experimental-acp`)".into(),
            category: ProviderCategory::Acp,
            protocol: ProviderProtocol::Acp,
            base_url: "acp://gemini".into(),
            env_var: Some("GEMINI_API_KEY".into()),
            requires_api_key: false,
            default_models: vec!["default".into()],
            api_key_placeholder: "Uses Gemini CLI auth or GEMINI_API_KEY".into(),
            acp_command: Some("gemini".into()),
            acp_args: vec!["--experimental-acp".into()],
        },
        ProviderPreset {
            id: "dive-acp".into(),
            name: "Dive (ACP)".into(),
            description: "Federate or nest another Dive harness over ACP (`dive acp`)".into(),
            category: ProviderCategory::Acp,
            protocol: ProviderProtocol::Acp,
            base_url: "acp://dive".into(),
            env_var: None,
            requires_api_key: false,
            default_models: vec!["default".into()],
            api_key_placeholder: "Uses target Dive runtime config".into(),
            acp_command: Some("dive".into()),
            acp_args: vec!["acp".into()],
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

/// Fallback heuristic context window lookup by model name when neither the provider nor
/// `/models` metadata specifies an explicit window.
pub fn default_model_context_window(model: &str) -> u64 {
    let m = model.to_ascii_lowercase();
    if m.contains("gemini") || m.contains("gpt-4.1") {
        1_000_000
    } else if m.contains("gpt-5") {
        400_000
    } else if m.contains("claude") || m.contains("o3") || m.contains("o4") {
        200_000
    } else {
        128_000
    }
}

/// Infer the canonical model family (e.g. `deepseek`, `openai`, `anthropic`, `google`, `qwen`)
/// from a model identifier so cross-family switches on shared gateways (such as switching from
/// `deepseek-flash` to `gpt-6.3-astra` on ModelHub or OpenRouter) trigger a proper context handoff
/// and strip incompatible reasoning blocks.
pub fn model_family(model: &str) -> String {
    let trimmed = model.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    if tail.starts_with("deepseek") {
        return "deepseek".into();
    }
    if tail.starts_with("claude") {
        return "anthropic".into();
    }
    if tail.starts_with("gemini") || tail.starts_with("gemma") {
        return "google".into();
    }
    if tail.starts_with("gpt")
        || tail.starts_with("o1")
        || tail.starts_with("o3")
        || tail.starts_with("o4")
        || tail.starts_with("chatgpt")
        || tail.starts_with("codex")
        || tail.contains("astra")
        || tail.contains("sol")
    {
        return "openai".into();
    }
    if tail.starts_with("qwen") || tail.starts_with("qwq") {
        return "qwen".into();
    }
    if tail.starts_with("kimi") || tail.starts_with("moonshot") {
        return "kimi".into();
    }
    if tail.starts_with("glm") {
        return "glm".into();
    }
    if tail.starts_with("llama") {
        return "llama".into();
    }
    if tail.starts_with("mistral")
        || tail.starts_with("mixtral")
        || tail.starts_with("codestral")
        || tail.starts_with("devstral")
    {
        return "mistral".into();
    }
    if tail.starts_with("grok") {
        return "grok".into();
    }
    if tail.starts_with("minimax") {
        return "minimax".into();
    }
    tail.split(['-', ':', '_', '.'])
        .next()
        .unwrap_or(tail)
        .to_string()
}

/// Returns `true` when switching from `(from_provider, from_model)` to `(to_provider, to_model)`
/// crosses a provider boundary OR crosses model families on a shared gateway (e.g. `deepseek-flash`
/// -> `gpt-6.3-astra`), requiring a first-class Context Handoff.
pub fn requires_context_handoff(
    from_provider: &str,
    from_model: Option<&str>,
    to_provider: &str,
    to_model: Option<&str>,
) -> bool {
    if from_provider != to_provider {
        return true;
    }
    match (
        from_model.map(str::trim).filter(|s| !s.is_empty()),
        to_model.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(b)) if a != b => model_family(a) != model_family(b),
        _ => false,
    }
}

/// Returns `true` when staying on the same provider and same model family, but changing models
/// (e.g. `deepseek-chat` -> `deepseek-reasoner` or `gpt-6.2-sol` -> `gpt-6.3-astra`).
pub fn is_same_family_model_switch(
    from_provider: &str,
    from_model: Option<&str>,
    to_provider: &str,
    to_model: Option<&str>,
) -> bool {
    if from_provider != to_provider {
        return false;
    }
    match (
        from_model.map(str::trim).filter(|s| !s.is_empty()),
        to_model.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(b)) if a != b => model_family(a) == model_family(b),
        _ => false,
    }
}

/// Parses human-friendly token count inputs such as `"1048576"`, `"200,000"`, `"200k"`, `"1M"`, or
/// `"1.5m"`. Returns `None` for empty or invalid strings (or zero).
pub fn parse_token_count_shorthand(raw: &str) -> Option<u64> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ',' | '_' | ' '))
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    let (num_part, mult) = if let Some(prefix) = lower.strip_suffix('m') {
        (prefix, 1_000_000.0f64)
    } else if let Some(prefix) = lower.strip_suffix('k') {
        (prefix, 1_000.0f64)
    } else {
        (lower.as_str(), 1.0f64)
    };
    let val: f64 = num_part.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let rounded = (val * mult).round();
    if rounded < 1.0 || rounded > (u64::MAX as f64) {
        return None;
    }
    Some(rounded as u64)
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
    /// Optional provider-level context window override (tokens). When `None`, falls back to
    /// `model_context_windows[model]` and then `default_model_context_window(model)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Optional provider-level default `max_tokens` per completion step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Optional per-model context window overrides (populated from `/models` metadata or manual config).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_context_windows: BTreeMap<String, u64>,
    /// Optional per-model HTTP wire protocol overrides for multi-protocol gateways.
    /// Models not present here inherit the provider's default `protocol`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_protocols: BTreeMap<String, ProviderProtocol>,
    /// Executable command for ACP harness providers (`protocol == ProviderProtocol::Acp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_command: Option<String>,
    /// CLI arguments passed to the ACP harness subprocess.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acp_args: Vec<String>,
    /// Optional non-empty environment overrides for the ACP harness subprocess (values masked in public views if needed).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acp_env: BTreeMap<String, String>,
}

/// Split a shell-like argument string into individual argv tokens (supports single/double quotes and backslash escapes).
pub fn split_cli_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut has_token = false;

    for ch in raw.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            has_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            has_token = true;
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escape = true,
                _ => cur.push(ch),
            }
            has_token = true;
            continue;
        }
        match ch {
            '\\' => {
                escape = true;
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            c if c.is_whitespace() => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            _ => {
                cur.push(ch);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

impl ProviderProfile {
    /// Resolves the effective wire protocol for `model`:
    /// per-model HTTP override (when provider is not ACP) > provider default `protocol`.
    pub fn protocol_for_model(&self, model: &str) -> ProviderProtocol {
        if self.protocol.is_acp() {
            return ProviderProtocol::Acp;
        }
        self.model_protocols
            .get(model)
            .copied()
            .filter(|p| !p.is_acp())
            .unwrap_or(self.protocol)
    }

    /// Resolves the effective context window for `model`:
    /// per-model override > provider override > heuristic fallback.
    pub fn resolve_context_window(&self, model: &str) -> u64 {
        self.model_context_windows
            .get(model)
            .copied()
            .filter(|&w| w > 0)
            .or_else(|| self.context_window.filter(|&w| w > 0))
            .unwrap_or_else(|| default_model_context_window(model))
    }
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
            if p.protocol.is_acp() {
                assert!(
                    p.acp_command.as_deref().is_some_and(|c| !c.trim().is_empty()),
                    "ACP preset {} missing acp_command",
                    p.id
                );
            } else {
                assert!(
                    p.base_url.starts_with("http://") || p.base_url.starts_with("https://"),
                    "invalid base_url for {}: {}",
                    p.id,
                    p.base_url
                );
            }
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
        for acp_id in ["agy", "pi", "opencode", "codex", "claude", "gemini-acp", "dive-acp"] {
            let preset = find_provider_preset(acp_id).unwrap();
            assert_eq!(preset.protocol, ProviderProtocol::Acp);
            assert_eq!(preset.category, ProviderCategory::Acp);
        }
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
        assert_eq!(profile.context_window, None);
        assert_eq!(profile.max_output_tokens, None);
        assert!(profile.model_context_windows.is_empty());
        assert!(profile.model_protocols.is_empty());
        assert_eq!(
            profile.protocol_for_model("deepseek-reasoner"),
            ProviderProtocol::OpenAiCompatible
        );
    }

    #[test]
    fn context_window_resolution_and_shorthand_parsing() {
        assert_eq!(parse_token_count_shorthand("1048576"), Some(1_048_576));
        assert_eq!(parse_token_count_shorthand("200,000"), Some(200_000));
        assert_eq!(parse_token_count_shorthand("1M"), Some(1_000_000));
        assert_eq!(parse_token_count_shorthand("1.5m"), Some(1_500_000));
        assert_eq!(parse_token_count_shorthand("200k"), Some(200_000));
        assert_eq!(parse_token_count_shorthand("0"), None);
        assert_eq!(parse_token_count_shorthand(""), None);
        assert_eq!(parse_token_count_shorthand("abc"), None);

        let mut p = ProviderProfile {
            id: "gw".into(),
            name: "Gateway".into(),
            protocol: ProviderProtocol::Anthropic,
            base_url: "https://gw.example/v1".into(),
            has_api_key: true,
            models: vec!["m-large".into(), "m-other".into()],
            preset_id: None,
            context_window: Some(512_000),
            max_output_tokens: Some(65_536),
            model_context_windows: BTreeMap::from([("m-large".into(), 1_048_576)]),
            model_protocols: BTreeMap::from([("m-large".into(), ProviderProtocol::OpenAiResponses)]),
            acp_command: None,
            acp_args: vec![],
            acp_env: BTreeMap::new(),
        };
        assert_eq!(
            p.protocol_for_model("m-large"),
            ProviderProtocol::OpenAiResponses
        );
        assert_eq!(p.protocol_for_model("m-other"), ProviderProtocol::Anthropic);
        // Per-model override > provider override > heuristic fallback.
        assert_eq!(p.resolve_context_window("m-large"), 1_048_576);
        assert_eq!(p.resolve_context_window("m-other"), 512_000);
        p.context_window = None;
        assert_eq!(p.resolve_context_window("m-other"), 128_000);
        assert_eq!(p.resolve_context_window("claude-opus-4-7"), 200_000);
        assert_eq!(p.resolve_context_window("gemini-2.5-pro"), 1_000_000);
    }

    #[test]
    fn split_cli_args_handles_quotes_and_escapes() {
        assert_eq!(
            split_cli_args(r#"acp --model "gpt 5" --flag 'hello world' escaped\ arg"#),
            vec!["acp", "--model", "gpt 5", "--flag", "hello world", "escaped arg"]
        );
        assert!(split_cli_args("   ").is_empty());
    }

    #[test]
    fn model_family_detects_cross_family_handoffs_on_shared_gateways() {
        assert_eq!(model_family("deepseek-flash"), "deepseek");
        assert_eq!(model_family("deepseek-reasoner"), "deepseek");
        assert_eq!(model_family("gpt-6.3-astra"), "openai");
        assert_eq!(model_family("gpt-6.2-sol"), "openai");
        assert_eq!(model_family("anthropic/claude-sonnet-4-5"), "anthropic");
        assert_eq!(model_family("google/gemini-2.5-pro"), "google");

        // Same gateway, different model family -> requires full context handoff.
        assert!(requires_context_handoff(
            "modelhub",
            Some("deepseek-flash"),
            "modelhub",
            Some("gpt-6.3-astra")
        ));
        assert!(!is_same_family_model_switch(
            "modelhub",
            Some("deepseek-flash"),
            "modelhub",
            Some("gpt-6.3-astra")
        ));

        // Same gateway, same family, different model -> lightweight model switch.
        assert!(!requires_context_handoff(
            "modelhub",
            Some("deepseek-chat"),
            "modelhub",
            Some("deepseek-reasoner")
        ));
        assert!(is_same_family_model_switch(
            "modelhub",
            Some("deepseek-chat"),
            "modelhub",
            Some("deepseek-reasoner")
        ));

        // Different provider -> always requires context handoff.
        assert!(requires_context_handoff(
            "modelhub",
            Some("deepseek-chat"),
            "deepseek",
            Some("deepseek-chat")
        ));
    }
}

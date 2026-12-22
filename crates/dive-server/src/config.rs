use dive_llm::DeepSeekConfig;
use dive_proto::{
    ProjectEntry, ProviderProfile, ProviderProtocol, ReasoningEffort, RuntimeSettingsSnapshot,
    SandboxMode, find_provider_preset,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Legacy single-provider configuration (`llm.json`), automatically migrated into `runtime.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedLlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl PersistedLlmConfig {
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProvider {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub api_key: String,
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_context_windows: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_protocols: BTreeMap<String, ProviderProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acp_args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acp_env: BTreeMap<String, String>,
}

impl StoredProvider {
    pub(crate) fn to_public(&self) -> ProviderProfile {
        ProviderProfile {
            id: self.id.clone(),
            name: self.name.clone(),
            protocol: self.protocol,
            base_url: self.base_url.clone(),
            has_api_key: !self.api_key.trim().is_empty(),
            models: self.models.clone(),
            preset_id: self.preset_id.clone(),
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
            model_context_windows: self.model_context_windows.clone(),
            model_protocols: self.model_protocols.clone(),
            acp_command: self.acp_command.clone(),
            acp_args: self.acp_args.clone(),
            acp_env: self.acp_env.clone(),
        }
    }

    pub fn acp_spec(&self, cwd: Option<PathBuf>) -> Option<dive_acp::AcpAgentSpec> {
        if !self.protocol.is_acp() {
            return None;
        }
        let cmd = self
            .acp_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let mut spec = dive_acp::AcpAgentSpec::new(cmd)
            .with_args(self.acp_args.clone())
            .with_env(self.acp_env.clone());
        if let Some(dir) = cwd {
            spec = spec.with_cwd(dir);
        }
        Some(spec)
    }

    pub(crate) fn protocol_for_model(&self, model: &str) -> ProviderProtocol {
        if self.protocol.is_acp() {
            return ProviderProtocol::Acp;
        }
        self.model_protocols
            .get(model)
            .copied()
            .filter(|p| !p.is_acp())
            .unwrap_or(self.protocol)
    }

    pub(crate) fn resolve_context_window(&self, model: &str) -> usize {
        self.to_public().resolve_context_window(model) as usize
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedRuntimeConfig {
    pub providers: Vec<StoredProvider>,
    pub active_provider_id: String,
    pub active_model: String,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub projects: Vec<ProjectEntry>,
    #[serde(default)]
    pub active_project_id: Option<String>,
}

impl PersistedRuntimeConfig {
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let mut parsed: Self = serde_json::from_str(&raw).ok()?;
        if parsed.providers.is_empty() {
            return None;
        }
        if !parsed
            .providers
            .iter()
            .any(|p| p.id == parsed.active_provider_id)
        {
            parsed.active_provider_id = parsed.providers[0].id.clone();
        }
        if parsed.active_model.trim().is_empty() {
            parsed.active_model = parsed
                .active_provider()
                .models
                .first()
                .cloned()
                .unwrap_or_else(|| "deepseek-reasoner".into());
        }
        for provider in &mut parsed.providers {
            if provider.preset_id.is_none()
                && let Some(preset) = find_provider_preset(&provider.id)
            {
                provider.preset_id = Some(preset.id);
            }
        }
        Some(parsed)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, format!("{json}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub(crate) fn from_defaults_and_seed(
        seed: &DeepSeekConfig,
        legacy: Option<PersistedLlmConfig>,
    ) -> Self {
        let mut providers = Vec::new();
        let effective = legacy
            .map(|l| DeepSeekConfig::custom(l.base_url, l.api_key, l.model))
            .unwrap_or_else(|| seed.clone());

        let is_default_deepseek = effective.base_url.contains("api.deepseek.com");
        let is_default_ollama = effective.base_url.contains("127.0.0.1:11434")
            || effective.base_url.contains("localhost:11434");

        let active_provider_id = if !is_default_deepseek && !is_default_ollama {
            let label = infer_provider_name(&effective.base_url);
            let id = slugify_id(&label, &[], "provider");
            let mut models = vec![effective.default_model.clone()];
            for fallback in ["deepseek-reasoner", "deepseek-chat"] {
                if effective.default_model != fallback {
                    models.push(fallback.into());
                }
            }
            providers.push(StoredProvider {
                id: id.clone(),
                name: label,
                protocol: effective.protocol,
                base_url: effective.base_url.clone(),
                api_key: effective.api_key.clone(),
                models,
                preset_id: None,
                context_window: None,
                max_output_tokens: effective.default_max_tokens,
                model_context_windows: BTreeMap::new(),
                model_protocols: BTreeMap::new(),
                acp_command: None,
                acp_args: Vec::new(),
                acp_env: BTreeMap::new(),
            });
            id
        } else if is_default_ollama {
            "ollama".into()
        } else {
            "deepseek".into()
        };

        let mut deepseek_models = vec!["deepseek-reasoner".into(), "deepseek-chat".into()];
        if is_default_deepseek && !deepseek_models.contains(&effective.default_model) {
            deepseek_models.insert(0, effective.default_model.clone());
        }
        providers.push(StoredProvider {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: if is_default_deepseek {
                effective.api_key.clone()
            } else {
                String::new()
            },
            models: deepseek_models,
            preset_id: Some("deepseek".into()),
            context_window: None,
            max_output_tokens: None,
            model_context_windows: BTreeMap::new(),
            model_protocols: BTreeMap::new(),
            acp_command: None,
            acp_args: Vec::new(),
            acp_env: BTreeMap::new(),
        });

        if is_default_ollama {
            let mut ollama_models = vec!["deepseek-r1:14b".into(), "qwen2.5-coder:14b".into()];
            if !ollama_models.contains(&effective.default_model) {
                ollama_models.insert(0, effective.default_model.clone());
            }
            providers.push(StoredProvider {
                id: "ollama".into(),
                name: "Ollama (Local)".into(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "http://127.0.0.1:11434/v1".into(),
                api_key: effective.api_key.clone(),
                models: ollama_models,
                preset_id: Some("ollama".into()),
                context_window: None,
                max_output_tokens: None,
                model_context_windows: BTreeMap::new(),
                model_protocols: BTreeMap::new(),
                acp_command: None,
                acp_args: Vec::new(),
                acp_env: BTreeMap::new(),
            });
        }

        Self {
            providers,
            active_provider_id,
            active_model: effective.default_model,
            reasoning_effort: ReasoningEffort::Medium,
            sandbox_mode: SandboxMode::WorktreeOnly,
            projects: Vec::new(),
            active_project_id: None,
        }
    }

    pub(crate) fn ensure_seed_project(&mut self, root: &Path) -> bool {
        if !self.projects.is_empty() || !root.is_dir() {
            return false;
        }
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let name = canon
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "workspace".into());
        let id = slugify_id(&name, &[], "item");
        self.projects.push(ProjectEntry {
            id: id.clone(),
            name,
            path: canon.to_string_lossy().into_owned(),
        });
        self.active_project_id = Some(id);
        true
    }

    pub(crate) fn active_provider(&self) -> &StoredProvider {
        self.providers
            .iter()
            .find(|p| p.id == self.active_provider_id)
            .unwrap_or(&self.providers[0])
    }

    pub(crate) fn active_context_window(&self) -> usize {
        self.active_provider()
            .resolve_context_window(&self.active_model)
    }

    pub(crate) fn active_max_output_tokens(&self) -> Option<u32> {
        self.active_provider().max_output_tokens
    }

    pub(crate) fn active_deepseek_config(&self) -> DeepSeekConfig {
        let p = self.active_provider();
        if p.protocol.is_acp() {
            // Fall back to first non-ACP provider (if any) for auxiliary LLM tasks; main turns
            // dispatch directly via `AcpSessionManager`.
            if let Some(http_p) = self.providers.iter().find(|cand| !cand.protocol.is_acp()) {
                let fallback_model = http_p
                    .models
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "deepseek-reasoner".into());
                return DeepSeekConfig::with_protocol(
                    http_p.protocol_for_model(&fallback_model),
                    http_p.base_url.clone(),
                    http_p.api_key.clone(),
                    fallback_model,
                )
                .with_default_max_tokens(http_p.max_output_tokens);
            }
        }
        DeepSeekConfig::with_protocol(
            p.protocol_for_model(&self.active_model),
            p.base_url.clone(),
            p.api_key.clone(),
            self.active_model.clone(),
        )
        .with_default_max_tokens(p.max_output_tokens)
    }

    pub(crate) fn snapshot(&self) -> RuntimeSettingsSnapshot {
        RuntimeSettingsSnapshot {
            providers: self
                .providers
                .iter()
                .map(StoredProvider::to_public)
                .collect(),
            active_provider_id: self.active_provider_id.clone(),
            active_model: self.active_model.clone(),
            reasoning_effort: self.reasoning_effort,
            sandbox_mode: self.sandbox_mode,
            projects: self.projects.clone(),
            active_project_id: self.active_project_id.clone(),
        }
    }
}

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if (trimmed == "~" || trimmed.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME")
    {
        let rest = trimmed.trim_start_matches('~').trim_start_matches('/');
        return if rest.is_empty() {
            PathBuf::from(home)
        } else {
            PathBuf::from(home).join(rest)
        };
    }
    PathBuf::from(trimmed)
}

pub(crate) fn slugify_id(name: &str, existing_ids: &[String], fallback: &str) -> String {
    let mut base = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !base.is_empty() {
            base.push('-');
            prev_dash = true;
        }
    }
    let trimmed = base.trim_matches('-');
    let base = if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    };
    if !existing_ids.iter().any(|id| id == &base) {
        return base;
    }
    for i in 2..=999 {
        let candidate = format!("{base}-{i}");
        if !existing_ids.iter().any(|id| id == &candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", uuid::Uuid::new_v4().simple())
}

pub(crate) fn infer_provider_name(base_url: &str) -> String {
    if let Ok(url) = url::Url::parse(base_url)
        && let Some(host) = url.host_str()
        && let Some(first) = host.split('.').next()
        && !first.is_empty()
        && first.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        let mut chars = first.chars();
        if let Some(c0) = chars.next() {
            return format!("{}{}", c0.to_ascii_uppercase(), chars.as_str());
        }
    }
    "Custom".into()
}

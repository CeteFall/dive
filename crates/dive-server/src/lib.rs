pub mod ipc;

use chrono::Utc;
use dive_auth::{AuthError, PolicyGate, WhaleKeypair};
use dive_harness::{HarnessEngine, ToolRegistry, register_default_tools};
pub use dive_llm::DeepSeekConfig;
use dive_llm::{CompletionRequest, DeepSeekProvider, ModelProvider};
use dive_net::{NetError, NetworkConfig, RemoteRpcHandler, WhaleNetwork};
use dive_proto::{
    Capability, ImageAttachment, InferenceMessage, IslandEndpoint, LocalIpcRequest,
    LocalIpcResponse, ModelRole, OceanId, PresenceEvent, ProjectEntry, ProviderProfile,
    ProviderProtocol, ReasoningEffort, RpcError, RpcRequest, RpcResponse, RuntimeSettingsSnapshot,
    SandboxMode, ThreadEvent, ThreadId, ThreadSummary, TurnStreamChunk, WhaleActivity, WhaleId,
    WhaleProfile, find_provider_preset,
};
use dive_sandbox::{LocalProcessSandbox, SandboxPolicy};
use dive_store::{EventStore, SqliteStore, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use thiserror::Error;
use tracing::info;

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
}

impl StoredProvider {
    fn to_public(&self) -> ProviderProfile {
        ProviderProfile {
            id: self.id.clone(),
            name: self.name.clone(),
            protocol: self.protocol,
            base_url: self.base_url.clone(),
            has_api_key: !self.api_key.trim().is_empty(),
            models: self.models.clone(),
            preset_id: self.preset_id.clone(),
        }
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
            if provider.preset_id.is_none() {
                if let Some(preset) = find_provider_preset(&provider.id) {
                    provider.preset_id = Some(preset.id);
                }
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

    fn from_defaults_and_seed(seed: &DeepSeekConfig, legacy: Option<PersistedLlmConfig>) -> Self {
        let mut providers = Vec::new();
        let active_provider_id: String;
        let active_model: String;

        let effective = legacy
            .map(|l| DeepSeekConfig::custom(l.base_url, l.api_key, l.model))
            .unwrap_or_else(|| seed.clone());

        let is_default_deepseek = effective.base_url.contains("api.deepseek.com");
        let is_default_ollama = effective.base_url.contains("127.0.0.1:11434")
            || effective.base_url.contains("localhost:11434");

        if !is_default_deepseek && !is_default_ollama {
            let label = infer_provider_name(&effective.base_url);
            let id = slugify_provider_id(&label, &[]);
            let mut models = vec![effective.default_model.clone()];
            if effective.default_model != "deepseek-reasoner" {
                models.push("deepseek-reasoner".into());
            }
            if effective.default_model != "deepseek-chat" {
                models.push("deepseek-chat".into());
            }
            providers.push(StoredProvider {
                id: id.clone(),
                name: label,
                protocol: effective.protocol,
                base_url: effective.base_url.clone(),
                api_key: effective.api_key.clone(),
                models,
                preset_id: None,
            });
            active_provider_id = id;
            active_model = effective.default_model.clone();
        } else if is_default_ollama {
            active_provider_id = "ollama".into();
            active_model = effective.default_model.clone();
        } else {
            active_provider_id = "deepseek".into();
            active_model = effective.default_model.clone();
        }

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
        });

        let mut ollama_models = vec!["deepseek-r1:14b".into(), "qwen2.5-coder:14b".into()];
        if is_default_ollama && !ollama_models.contains(&effective.default_model) {
            ollama_models.insert(0, effective.default_model.clone());
        }
        providers.push(StoredProvider {
            id: "ollama".into(),
            name: "Ollama (Local)".into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: if is_default_ollama {
                effective.api_key.clone()
            } else {
                String::new()
            },
            models: ollama_models,
            preset_id: Some("ollama".into()),
        });

        Self {
            providers,
            active_provider_id,
            active_model,
            reasoning_effort: ReasoningEffort::Medium,
            sandbox_mode: SandboxMode::WorktreeOnly,
            projects: Vec::new(),
            active_project_id: None,
        }
    }

    fn ensure_seed_project(&mut self, root: &Path) -> bool {
        if !self.projects.is_empty() || !root.is_dir() {
            return false;
        }
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let name = canon
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "workspace".into());
        let id = slugify_id(&name, &[]);
        self.projects.push(ProjectEntry {
            id: id.clone(),
            name,
            path: canon.to_string_lossy().into_owned(),
        });
        self.active_project_id = Some(id);
        true
    }

    fn active_provider(&self) -> &StoredProvider {
        self.providers
            .iter()
            .find(|p| p.id == self.active_provider_id)
            .unwrap_or(&self.providers[0])
    }

    fn active_deepseek_config(&self) -> DeepSeekConfig {
        let p = self.active_provider();
        DeepSeekConfig::with_protocol(
            p.protocol,
            p.base_url.clone(),
            p.api_key.clone(),
            self.active_model.clone(),
        )
    }

    fn snapshot(&self) -> RuntimeSettingsSnapshot {
        RuntimeSettingsSnapshot {
            providers: self.providers.iter().map(StoredProvider::to_public).collect(),
            active_provider_id: self.active_provider_id.clone(),
            active_model: self.active_model.clone(),
            reasoning_effort: self.reasoning_effort,
            sandbox_mode: self.sandbox_mode,
            projects: self.projects.clone(),
            active_project_id: self.active_project_id.clone(),
        }
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" || trimmed.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            let rest = trimmed.trim_start_matches('~').trim_start_matches('/');
            return if rest.is_empty() {
                PathBuf::from(home)
            } else {
                PathBuf::from(home).join(rest)
            };
        }
    }
    PathBuf::from(trimmed)
}

fn slugify_id(name: &str, existing_ids: &[String]) -> String {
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
    let base = base.trim_matches('-').to_string();
    let base = if base.is_empty() {
        "item".to_string()
    } else {
        base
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

fn infer_provider_name(base_url: &str) -> String {
    if let Ok(url) = url::Url::parse(base_url) {
        if let Some(host) = url.host_str() {
            if let Some(first) = host.split('.').next() {
                if !first.is_empty() && first.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    let mut chars = first.chars();
                    if let Some(c0) = chars.next() {
                        return format!("{}{}", c0.to_ascii_uppercase(), chars.as_str());
                    }
                }
            }
        }
    }
    "Custom".into()
}

fn slugify_provider_id(name: &str, existing: &[StoredProvider]) -> String {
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
    let base = base.trim_matches('-').to_string();
    let base = if base.is_empty() {
        "provider".to_string()
    } else {
        base
    };
    if !existing.iter().any(|p| p.id == base) {
        return base;
    }
    for i in 2..=999 {
        let candidate = format!("{base}-{i}");
        if !existing.iter().any(|p| p.id == candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", uuid::Uuid::new_v4().simple())
}

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("network error: {0}")]
    Net(#[from] NetError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone)]
pub struct WhaleServerConfig {
    pub display_name: String,
    pub accent_color: String,
    pub worktree_root: PathBuf,
    pub islands: Vec<IslandEndpoint>,
    pub allow_default_relays: bool,
    pub force_relay_only: bool,
    pub offers_inference: bool,
    pub deepseek: DeepSeekConfig,
    pub runtime_config_path: Option<PathBuf>,
}

/// Core Whale daemon state shared between local IPC and remote `dive-net` RPC handlers.
/// SECURITY INVARIANT: Every remote request MUST pass through `policy_gate` before touching
/// `llm`, `harness`, `store`, or `sandbox`.
pub struct WhaleDaemon {
    keypair: WhaleKeypair,
    profile: RwLock<WhaleProfile>,
    ocean_id: OceanId,
    islands: Vec<IslandEndpoint>,
    policy_gate: RwLock<PolicyGate>,
    presence: RwLock<BTreeMap<WhaleId, PresenceEvent>>,
    store: Arc<dyn EventStore>,
    runtime_state: RwLock<PersistedRuntimeConfig>,
    runtime_config_path: Option<PathBuf>,
    llm_config: RwLock<DeepSeekConfig>,
    llm: RwLock<Arc<DeepSeekProvider>>,
    harness: RwLock<Arc<HarnessEngine>>,
    worktree_root: PathBuf,
}

impl std::fmt::Debug for WhaleDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let profile = self.profile.read().expect("profile lock poisoned");
        f.debug_struct("WhaleDaemon")
            .field("whale_id", &profile.whale_id)
            .field("display_name", &profile.display_name)
            .finish()
    }
}

impl WhaleDaemon {
    fn build_llm_and_harness(
        deepseek: &DeepSeekConfig,
        reasoning_effort: ReasoningEffort,
        store: Arc<dyn EventStore>,
    ) -> (Arc<DeepSeekProvider>, Arc<HarnessEngine>) {
        let llm = Arc::new(DeepSeekProvider::new(deepseek.clone()));
        let provider: Arc<dyn ModelProvider> = llm.clone();
        let sandbox = Arc::new(LocalProcessSandbox);
        let mut registry = ToolRegistry::new();
        register_default_tools(&mut registry);

        let os_note = match std::env::consts::OS {
            "macos" => "macOS (BSD find/sed/grep; avoid GNU-only flags such as `find -printf`)",
            "linux" => "Linux",
            "windows" => "Windows",
            other => other,
        };
        let system_prompt = format!(
            "You are Dive, a coding agent running on {os_note}.\n\
             - Use `find_files`, `search_text`, `read_file`, and `list_dir` for exploring the repository, and `run_command` (prefer the `command` shell parameter) for git/build/test commands.\n\
             - Before calling tools, output a brief 1-sentence progress note (in the user's language) stating what you are about to check or do.\n\
             - Batch independent read-only tool calls together when helpful, and deliver a clear, structured final answer."
        );

        let harness = Arc::new(
            HarnessEngine::new(
                provider,
                sandbox,
                store,
                registry,
                system_prompt,
                deepseek.default_model.clone(),
            )
            .with_reasoning_effort(reasoning_effort),
        );
        (llm, harness)
    }

    pub fn new(
        keypair: WhaleKeypair,
        config: WhaleServerConfig,
        store: Arc<dyn EventStore>,
    ) -> Self {
        let (mut runtime_state, mut should_save) =
            if let Some(path) = config.runtime_config_path.as_deref() {
                if let Some(loaded) = PersistedRuntimeConfig::load(path) {
                    (loaded, false)
                } else {
                    let legacy_path = path.with_file_name("llm.json");
                    let legacy = PersistedLlmConfig::load(&legacy_path);
                    let had_legacy = legacy.is_some();
                    (
                        PersistedRuntimeConfig::from_defaults_and_seed(&config.deepseek, legacy),
                        had_legacy,
                    )
                }
            } else {
                (
                    PersistedRuntimeConfig::from_defaults_and_seed(&config.deepseek, None),
                    false,
                )
            };

        if runtime_state.ensure_seed_project(&config.worktree_root) {
            should_save = true;
        }

        if should_save {
            if let Some(path) = config.runtime_config_path.as_deref() {
                let _ = runtime_state.save(path);
            }
        }

        let effective_deepseek = runtime_state.active_deepseek_config();
        let whale_id = keypair.whale_id();
        let profile = WhaleProfile {
            whale_id,
            display_name: config.display_name,
            accent_color: config.accent_color,
            offers_inference: config.offers_inference,
            models: vec![effective_deepseek.default_model.clone()],
        };

        let (llm, harness) = Self::build_llm_and_harness(
            &effective_deepseek,
            runtime_state.reasoning_effort,
            store.clone(),
        );

        let ocean_id = OceanId::new();
        let mut initial_presence = BTreeMap::new();
        initial_presence.insert(
            profile.whale_id.clone(),
            PresenceEvent {
                ocean_id: ocean_id.clone(),
                profile: profile.clone(),
                activity: WhaleActivity::DivingIn,
                status_line: Some("Local Whale ready".into()),
                timestamp: Utc::now(),
            },
        );

        Self {
            keypair,
            profile: RwLock::new(profile),
            ocean_id,
            islands: config.islands,
            policy_gate: RwLock::new(PolicyGate::new()),
            presence: RwLock::new(initial_presence),
            store,
            runtime_state: RwLock::new(runtime_state),
            runtime_config_path: config.runtime_config_path,
            llm_config: RwLock::new(effective_deepseek),
            llm: RwLock::new(llm),
            harness: RwLock::new(harness),
            worktree_root: config.worktree_root,
        }
    }

    fn apply_runtime_state(&self, state: &PersistedRuntimeConfig) -> RuntimeSettingsSnapshot {
        let cfg = state.active_deepseek_config();
        let (llm, harness) =
            Self::build_llm_and_harness(&cfg, state.reasoning_effort, self.store.clone());
        *self.llm_config.write().expect("llm_config lock poisoned") = cfg;
        *self.llm.write().expect("llm lock poisoned") = llm;
        *self.harness.write().expect("harness lock poisoned") = harness;
        self.profile.write().expect("profile lock poisoned").models =
            vec![state.active_model.clone()];
        if let Some(path) = &self.runtime_config_path {
            let _ = state.save(path);
        }
        state.snapshot()
    }

    pub fn runtime_settings(&self) -> RuntimeSettingsSnapshot {
        self.runtime_state
            .read()
            .expect("runtime_state lock poisoned")
            .snapshot()
    }

    pub fn select_provider(
        &self,
        provider_id: &str,
        model: Option<String>,
    ) -> Result<RuntimeSettingsSnapshot, String> {
        let snapshot = {
            let mut state = self
                .runtime_state
                .write()
                .expect("runtime_state lock poisoned");
            let Some(provider) = state.providers.iter_mut().find(|p| p.id == provider_id) else {
                return Err(format!("provider `{provider_id}` not found"));
            };
            let chosen_model = match model {
                Some(m) if !m.trim().is_empty() => {
                    let trimmed = m.trim().to_string();
                    if !provider.models.contains(&trimmed) {
                        provider.models.push(trimmed.clone());
                    }
                    trimmed
                }
                _ => provider
                    .models
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "deepseek-reasoner".into()),
            };
            state.active_provider_id = provider_id.to_string();
            state.active_model = chosen_model;
            self.apply_runtime_state(&state)
        };
        Ok(snapshot)
    }

    pub fn select_model(&self, model: &str) -> Result<RuntimeSettingsSnapshot, String> {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return Err("model name cannot be empty".into());
        }
        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        let active_id = state.active_provider_id.clone();
        if let Some(provider) = state.providers.iter_mut().find(|p| p.id == active_id) {
            if !provider.models.iter().any(|m| m == trimmed) {
                provider.models.push(trimmed.to_string());
            }
        }
        state.active_model = trimmed.to_string();
        Ok(self.apply_runtime_state(&state))
    }

    pub fn set_reasoning_effort(&self, effort: ReasoningEffort) -> RuntimeSettingsSnapshot {
        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        state.reasoning_effort = effort;
        self.apply_runtime_state(&state)
    }

    pub fn set_sandbox_mode(&self, mode: SandboxMode) -> RuntimeSettingsSnapshot {
        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        state.sandbox_mode = mode;
        let snapshot = state.snapshot();
        if let Some(path) = &self.runtime_config_path {
            let _ = state.save(path);
        }
        snapshot
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_provider(
        &self,
        id: String,
        name: String,
        protocol: ProviderProtocol,
        base_url: String,
        api_key: Option<String>,
        models: Vec<String>,
        preset_id: Option<String>,
        make_active: bool,
    ) -> Result<RuntimeSettingsSnapshot, String> {
        let name = name.trim().to_string();
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        if name.is_empty() {
            return Err("provider name cannot be empty".into());
        }
        if base_url.is_empty() {
            return Err("provider base URL cannot be empty".into());
        }
        match url::Url::parse(&base_url) {
            Ok(parsed) if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() => {}
            _ => {
                return Err(format!(
                    "provider base URL must be a valid http:// or https:// URL: `{base_url}`"
                ));
            }
        }

        let mut cleaned_models: Vec<String> = Vec::new();
        for m in models {
            let trimmed = m.trim();
            if !trimmed.is_empty() && !cleaned_models.iter().any(|existing| existing == trimmed) {
                cleaned_models.push(trimmed.to_string());
            }
        }

        let normalized_preset_id = preset_id
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty());
        let preset_meta = normalized_preset_id
            .as_deref()
            .and_then(find_provider_preset);

        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        let target_id = if id.trim().is_empty() {
            if let Some(ref pid) = normalized_preset_id {
                if !state.providers.iter().any(|p| p.id == *pid) {
                    pid.clone()
                } else {
                    slugify_provider_id(&name, &state.providers)
                }
            } else {
                slugify_provider_id(&name, &state.providers)
            }
        } else {
            id.trim().to_string()
        };

        let first_model = if let Some(existing) = state.providers.iter_mut().find(|p| p.id == target_id)
        {
            existing.name = name;
            existing.protocol = protocol;
            existing.base_url = base_url;
            if let Some(pid) = normalized_preset_id {
                existing.preset_id = Some(pid);
            }
            if let Some(key) = api_key {
                if !key.trim().is_empty() {
                    existing.api_key = key.trim().to_string();
                }
            }
            if !cleaned_models.is_empty() {
                existing.models = cleaned_models;
            } else if existing.models.is_empty() {
                existing.models = preset_meta
                    .map(|p| p.default_models)
                    .unwrap_or_else(|| vec!["deepseek-reasoner".into()]);
            }
            existing.models[0].clone()
        } else {
            let new_models = if cleaned_models.is_empty() {
                preset_meta
                    .as_ref()
                    .map(|p| p.default_models.clone())
                    .unwrap_or_else(|| vec!["deepseek-reasoner".into()])
            } else {
                cleaned_models
            };
            let explicit_key = api_key
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty());
            let resolved_key = explicit_key.or_else(|| {
                preset_meta
                    .as_ref()
                    .and_then(|p| p.env_var.as_deref())
                    .and_then(|var| std::env::var(var).ok())
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            });
            let m0 = new_models[0].clone();
            state.providers.push(StoredProvider {
                id: target_id.clone(),
                name,
                protocol,
                base_url,
                api_key: resolved_key.unwrap_or_default(),
                models: new_models,
                preset_id: normalized_preset_id,
            });
            m0
        };

        if make_active {
            state.active_provider_id = target_id.clone();
            state.active_model = first_model;
        } else if state.active_provider_id == target_id {
            let still_present = state
                .providers
                .iter()
                .find(|p| p.id == target_id)
                .map(|p| p.models.contains(&state.active_model))
                .unwrap_or(false);
            if !still_present {
                state.active_model = first_model;
            }
        }

        Ok(self.apply_runtime_state(&state))
    }

    pub async fn fetch_provider_models(
        &self,
        provider_id: Option<String>,
        protocol: ProviderProtocol,
        base_url: String,
        api_key: Option<String>,
    ) -> Result<Vec<String>, String> {
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        match url::Url::parse(&base_url) {
            Ok(parsed) if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() => {}
            _ => {
                return Err(format!(
                    "provider base URL must be a valid http:// or https:// URL: `{base_url}`"
                ));
            }
        }

        let explicit_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        let resolved_key = if let Some(key) = explicit_key {
            key
        } else if let Some(pid) = provider_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let state = self
                .runtime_state
                .read()
                .expect("runtime_state lock poisoned");
            state
                .providers
                .iter()
                .find(|p| p.id == pid)
                .map(|p| p.api_key.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };

        let client = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            protocol,
            base_url,
            resolved_key,
            String::new(),
        ));
        client.fetch_models().await.map_err(|e| e.to_string())
    }

    pub fn delete_provider(&self, id: &str) -> Result<RuntimeSettingsSnapshot, String> {
        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        if state.providers.len() <= 1 {
            return Err("cannot delete the last configured provider".into());
        }
        let prev_len = state.providers.len();
        state.providers.retain(|p| p.id != id);
        if state.providers.len() == prev_len {
            return Err(format!("provider `{id}` not found"));
        }
        if state.active_provider_id == id {
            state.active_provider_id = state.providers[0].id.clone();
            state.active_model = state.providers[0]
                .models
                .first()
                .cloned()
                .unwrap_or_else(|| "deepseek-reasoner".into());
        }
        Ok(self.apply_runtime_state(&state))
    }

    pub fn select_project(
        &self,
        project_id: Option<String>,
    ) -> Result<RuntimeSettingsSnapshot, String> {
        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        if let Some(ref pid) = project_id {
            if !state.projects.iter().any(|p| p.id == *pid) {
                return Err(format!("project `{pid}` not found"));
            }
        }
        state.active_project_id = project_id;
        let snapshot = state.snapshot();
        if let Some(path) = &self.runtime_config_path {
            let _ = state.save(path);
        }
        Ok(snapshot)
    }

    pub fn add_project(
        &self,
        raw_path: String,
        name: Option<String>,
        make_active: bool,
    ) -> Result<RuntimeSettingsSnapshot, String> {
        let expanded = expand_tilde(&raw_path);
        if !expanded.is_dir() {
            return Err(format!(
                "project directory does not exist: {}",
                expanded.display()
            ));
        }
        let canon = std::fs::canonicalize(&expanded).unwrap_or(expanded);
        let canon_str = canon.to_string_lossy().into_owned();

        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");

        if let Some(existing) = state.projects.iter().find(|p| p.path == canon_str) {
            if make_active {
                state.active_project_id = Some(existing.id.clone());
            }
        } else {
            let derived_name = name
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .or_else(|| {
                    canon
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|n| !n.is_empty())
                })
                .unwrap_or_else(|| "project".into());
            let existing_ids: Vec<String> = state.projects.iter().map(|p| p.id.clone()).collect();
            let id = slugify_id(&derived_name, &existing_ids);
            state.projects.push(ProjectEntry {
                id: id.clone(),
                name: derived_name,
                path: canon_str,
            });
            if make_active {
                state.active_project_id = Some(id);
            }
        }

        let snapshot = state.snapshot();
        if let Some(path) = &self.runtime_config_path {
            let _ = state.save(path);
        }
        Ok(snapshot)
    }

    pub fn remove_project(&self, id: &str) -> Result<RuntimeSettingsSnapshot, String> {
        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        let prev_len = state.projects.len();
        state.projects.retain(|p| p.id != id);
        if state.projects.len() == prev_len {
            return Err(format!("project `{id}` not found"));
        }
        if state.active_project_id.as_deref() == Some(id) {
            state.active_project_id = None;
        }
        let snapshot = state.snapshot();
        if let Some(path) = &self.runtime_config_path {
            let _ = state.save(path);
        }
        Ok(snapshot)
    }

    pub fn configure_llm(&self, base_url: String, api_key: String, model: String) {
        let mut state = self
            .runtime_state
            .write()
            .expect("runtime_state lock poisoned");
        let active_id = state.active_provider_id.clone();
        if let Some(provider) = state.providers.iter_mut().find(|p| p.id == active_id) {
            provider.base_url = base_url.trim().trim_end_matches('/').to_string();
            if !api_key.trim().is_empty() {
                provider.api_key = api_key.trim().to_string();
            }
            let model_trimmed = model.trim().to_string();
            if !model_trimmed.is_empty() {
                if !provider.models.contains(&model_trimmed) {
                    provider.models.insert(0, model_trimmed.clone());
                }
                state.active_model = model_trimmed;
            }
        }
        let _ = self.apply_runtime_state(&state);
    }

    pub fn set_local_activity(&self, activity: WhaleActivity, status_line: Option<String>) {
        let profile = self.profile.read().expect("profile lock poisoned").clone();
        let mut map = self.presence.write().expect("presence lock poisoned");
        map.insert(
            profile.whale_id.clone(),
            PresenceEvent {
                ocean_id: self.ocean_id.clone(),
                profile,
                activity,
                status_line,
                timestamp: Utc::now(),
            },
        );
    }

    pub fn record_remote_presence(&self, event: PresenceEvent) {
        let mut map = self.presence.write().expect("presence lock poisoned");
        map.insert(event.profile.whale_id.clone(), event);
    }

    pub fn whale_id(&self) -> WhaleId {
        self.keypair.whale_id()
    }

    pub fn profile(&self) -> WhaleProfile {
        self.profile.read().expect("profile lock poisoned").clone()
    }

    pub fn policy_gate(&self) -> &RwLock<PolicyGate> {
        &self.policy_gate
    }

    pub fn store(&self) -> &Arc<dyn EventStore> {
        &self.store
    }

    pub async fn start_network(
        self: &Arc<Self>,
        islands: Vec<IslandEndpoint>,
        allow_default_relays: bool,
        force_relay_only: bool,
    ) -> Result<WhaleNetwork, ServerError> {
        let net = WhaleNetwork::bind(
            NetworkConfig {
                secret_key_bytes: self.keypair.secret_bytes(),
                islands,
                allow_default_relays,
                force_relay_only,
            },
            Some(self.clone()),
        )
        .await?;
        info!(whale_id = %self.whale_id(), name = %self.profile().display_name, "whale daemon online");
        Ok(net)
    }

    pub fn create_thread(
        &self,
        title: impl Into<String>,
        worktree: Option<String>,
        shared_in_ocean: bool,
    ) -> Result<ThreadSummary, StoreError> {
        let now = Utc::now();
        let summary = ThreadSummary {
            id: ThreadId::new(),
            title: title.into(),
            worktree,
            shared_in_ocean,
            pinned: false,
            archived: false,
            created_at: now,
            updated_at: now,
        };
        self.store.upsert_thread(&summary)?;
        Ok(summary)
    }

    pub async fn generate_thread_title(
        &self,
        thread_id: ThreadId,
    ) -> Result<ThreadSummary, String> {
        let events = self
            .store
            .load_events(thread_id)
            .map_err(|e| e.to_string())?;

        let mut snippets = Vec::new();
        let mut first_user_prompt: Option<String> = None;
        for ev in &events {
            match ev {
                ThreadEvent::UserMessage {
                    content, images, ..
                } => {
                    let effective = if content.trim().is_empty() && !images.is_empty() {
                        format!(
                            "[attached {} image{}]",
                            images.len(),
                            if images.len() == 1 { "" } else { "s" }
                        )
                    } else if !images.is_empty() {
                        format!(
                            "{content} [{} image{}]",
                            images.len(),
                            if images.len() == 1 { "" } else { "s" }
                        )
                    } else {
                        content.clone()
                    };
                    if first_user_prompt.is_none() {
                        first_user_prompt = Some(effective.clone());
                    }
                    let clipped: String = effective.chars().take(320).collect();
                    snippets.push(format!("User: {clipped}"));
                }
                ThreadEvent::AssistantMessage { content, .. } => {
                    let clipped: String = content.chars().take(320).collect();
                    snippets.push(format!("Assistant: {clipped}"));
                }
                _ => {}
            }
            if snippets.len() >= 4 {
                break;
            }
        }

        if snippets.is_empty() {
            return self
                .store
                .get_thread(thread_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "thread not found".into());
        }

        let llm = self.llm.read().expect("llm lock poisoned").clone();
        let model = self
            .llm_config
            .read()
            .expect("llm_config lock poisoned")
            .default_model
            .clone();

        let prompt_body = snippets.join("\n\n");
        let llm_resp = llm
            .complete(&CompletionRequest {
                model,
                system_prompt: "You generate short, clear titles for software engineering chat sessions. Output ONLY the title (3 to 6 words, same language as the user's message, no quotes, no markdown, no trailing punctuation).".into(),
                messages: vec![InferenceMessage {
                    role: ModelRole::User,
                    content: format!("Conversation:\n{prompt_body}\n\nTitle:"),
                    images: vec![],
                    reasoning_content: None,
                    tool_call_id: None,
                    tool_calls: vec![],
                }],
                tools: BTreeMap::new(),
                enable_reasoning: false,
                reasoning_effort: ReasoningEffort::Off,
                max_tokens: Some(512),
            })
            .await;

        let candidate = match llm_resp {
            Ok(resp) => clean_generated_title(&resp.content),
            Err(_) => String::new(),
        };

        let final_title = if !candidate.is_empty() {
            candidate
        } else if let Some(first) = first_user_prompt {
            clean_generated_title(&first)
        } else {
            "Untitled Session".into()
        };

        self.store
            .rename_thread(thread_id, &final_title)
            .map_err(|e| e.to_string())
    }

    pub async fn run_local_prompt(
        &self,
        thread_id: ThreadId,
        prompt: String,
        images: Vec<ImageAttachment>,
    ) -> Result<String, String> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        self.run_local_prompt_streaming(thread_id, prompt, images, tx)
            .await
    }

    pub async fn run_local_prompt_streaming(
        &self,
        thread_id: ThreadId,
        prompt: String,
        images: Vec<ImageAttachment>,
        tx: tokio::sync::mpsc::UnboundedSender<LocalIpcResponse>,
    ) -> Result<String, String> {
        let prior_user_msgs = self
            .store
            .load_events(thread_id)
            .map(|evs| {
                evs.iter()
                    .filter(|e| matches!(e, ThreadEvent::UserMessage { .. }))
                    .count()
            })
            .unwrap_or(0);

        let (sandbox_mode, effort, active_model, active_provider_name) = {
            let st = self
                .runtime_state
                .read()
                .expect("runtime_state lock poisoned");
            (
                st.sandbox_mode,
                st.reasoning_effort,
                st.active_model.clone(),
                st.active_provider().name.clone(),
            )
        };
        self.set_local_activity(
            WhaleActivity::DeepThinking,
            Some(format!("{active_provider_name} reasoning...")),
        );

        let thread_worktree = self
            .store
            .get_thread(thread_id)
            .ok()
            .flatten()
            .and_then(|s| s.worktree)
            .filter(|w| !w.trim().is_empty());

        let (policy, harness) = if let Some(wt_path) = thread_worktree {
            let root = PathBuf::from(wt_path);
            let policy = match sandbox_mode {
                SandboxMode::ReadOnly => SandboxPolicy::read_only(root),
                SandboxMode::WorktreeOnly => SandboxPolicy::strict(root),
                SandboxMode::FullAccess => SandboxPolicy::full_access(root),
            };
            let harness = self.harness.read().expect("harness lock poisoned").clone();
            (policy, harness)
        } else {
            // "No Project" mode: project-free conversational assistant with no local workspace tools.
            let llm: Arc<dyn ModelProvider> = self.llm.read().expect("llm lock poisoned").clone();
            let no_project_harness = Arc::new(
                HarnessEngine::new(
                    llm,
                    Arc::new(LocalProcessSandbox),
                    self.store.clone(),
                    ToolRegistry::new(),
                    "You are Dive, a DeepSeek-native coding assistant running in No Project mode (no local workspace directory is attached).",
                    active_model,
                )
                .with_reasoning_effort(effort),
            );
            (
                SandboxPolicy::read_only(self.worktree_root.clone()),
                no_project_harness,
            )
        };
        let tx_chunks = tx.clone();
        let res = harness
            .run_turn_streaming_with_images(
                thread_id,
                self.whale_id(),
                prompt,
                images,
                &policy,
                &move |chunk| {
                    let _ = tx_chunks.send(LocalIpcResponse::StreamChunk { thread_id, chunk });
                },
            )
            .await
            .map_err(|e| e.to_string());
        self.set_local_activity(WhaleActivity::Idle, Some("Ready".into()));

        // Auto-generate a crisp session title after the first completed turn, streaming the update live.
        if res.is_ok() && prior_user_msgs == 0 {
            let _ = tx.send(LocalIpcResponse::StreamChunk {
                thread_id,
                chunk: TurnStreamChunk::TitleGenerating,
            });
            if let Ok(summary) = self.generate_thread_title(thread_id).await {
                let _ = tx.send(LocalIpcResponse::StreamChunk {
                    thread_id,
                    chunk: TurnStreamChunk::TitleUpdated(summary),
                });
            }
        }
        res
    }

    /// Handle a trusted local control-plane IPC command from `dive-cli` or `dive-ui`.
    pub async fn handle_local_ipc(
        &self,
        network: Option<&WhaleNetwork>,
        req: LocalIpcRequest,
    ) -> LocalIpcResponse {
        match req {
            LocalIpcRequest::Status => {
                let direct_addrs = network
                    .map(|n| n.direct_addrs().into_iter().map(|a| a.to_string()).collect())
                    .unwrap_or_default();
                LocalIpcResponse::Status {
                    profile: self.profile(),
                    islands: self.islands.clone(),
                    direct_addrs,
                }
            }
            LocalIpcRequest::ListThreads => match self.store.list_threads() {
                Ok(t) => LocalIpcResponse::Threads(t),
                Err(e) => LocalIpcResponse::Error(RpcError {
                    code: "STORE_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            LocalIpcRequest::GetThreadEvents { thread_id } => {
                match self.store.load_events(thread_id) {
                    Ok(ev) => LocalIpcResponse::ThreadEvents(ev),
                    Err(e) => LocalIpcResponse::Error(RpcError {
                        code: "STORE_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            LocalIpcRequest::CreateThread {
                title,
                worktree,
                shared_in_ocean,
            } => match self.create_thread(title, worktree, shared_in_ocean) {
                Ok(s) => LocalIpcResponse::ThreadCreated(s),
                Err(e) => LocalIpcResponse::Error(RpcError {
                    code: "STORE_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            LocalIpcRequest::RenameThread { thread_id, title } => {
                let cleaned = title.trim();
                if cleaned.is_empty() {
                    return LocalIpcResponse::Error(RpcError {
                        code: "INVALID_TITLE".into(),
                        message: "Thread title cannot be empty".into(),
                    });
                }
                match self.store.rename_thread(thread_id, cleaned) {
                    Ok(s) => LocalIpcResponse::ThreadUpdated(s),
                    Err(e) => LocalIpcResponse::Error(RpcError {
                        code: "STORE_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            LocalIpcRequest::GenerateThreadTitle { thread_id } => {
                match self.generate_thread_title(thread_id).await {
                    Ok(s) => LocalIpcResponse::ThreadUpdated(s),
                    Err(message) => LocalIpcResponse::Error(RpcError {
                        code: "TITLE_ERROR".into(),
                        message,
                    }),
                }
            }
            LocalIpcRequest::SetThreadPinned { thread_id, pinned } => {
                match self.store.set_thread_pinned(thread_id, pinned) {
                    Ok(s) => LocalIpcResponse::ThreadUpdated(s),
                    Err(e) => LocalIpcResponse::Error(RpcError {
                        code: "STORE_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            LocalIpcRequest::SetThreadArchived {
                thread_id,
                archived,
            } => match self.store.set_thread_archived(thread_id, archived) {
                Ok(s) => LocalIpcResponse::ThreadUpdated(s),
                Err(e) => LocalIpcResponse::Error(RpcError {
                    code: "STORE_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            LocalIpcRequest::SetThreadShared {
                thread_id,
                shared_in_ocean,
            } => match self.store.set_thread_shared(thread_id, shared_in_ocean) {
                Ok(s) => LocalIpcResponse::ThreadUpdated(s),
                Err(e) => LocalIpcResponse::Error(RpcError {
                    code: "STORE_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            LocalIpcRequest::DuplicateThread { thread_id } => {
                match self.store.duplicate_thread(thread_id) {
                    Ok(s) => LocalIpcResponse::ThreadCreated(s),
                    Err(e) => LocalIpcResponse::Error(RpcError {
                        code: "STORE_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            LocalIpcRequest::DeleteThread { thread_id } => {
                match self.store.delete_thread(thread_id) {
                    Ok(()) => LocalIpcResponse::Ok,
                    Err(e) => LocalIpcResponse::Error(RpcError {
                        code: "STORE_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            LocalIpcRequest::SendPrompt {
                thread_id,
                prompt,
                images,
            }
            | LocalIpcRequest::SendPromptStream {
                thread_id,
                prompt,
                images,
            } => match self.run_local_prompt(thread_id, prompt, images).await {
                Ok(answer) => LocalIpcResponse::TurnCompleted { thread_id, answer },
                Err(message) => LocalIpcResponse::Error(RpcError {
                    code: "HARNESS_ERROR".into(),
                    message,
                }),
            },
            LocalIpcRequest::GrantPeer {
                peer,
                role,
                allowed_repos,
                require_host_approval,
            } => {
                self.policy_gate.write().unwrap().grant_role(
                    peer.clone(),
                    role,
                    allowed_repos,
                    require_host_approval,
                );
                let _ = self.store.record_audit(
                    &self.whale_id(),
                    "acl.grant",
                    &format!("granted {role:?} to {peer}"),
                );
                LocalIpcResponse::Ok
            }
            LocalIpcRequest::RevokePeer { peer } => {
                self.policy_gate.write().unwrap().revoke(&peer);
                let _ = self
                    .store
                    .record_audit(&self.whale_id(), "acl.revoke", &format!("revoked {peer}"));
                LocalIpcResponse::Ok
            }
            LocalIpcRequest::ListPeers => {
                let peers = self.policy_gate.read().unwrap().list_grants();
                LocalIpcResponse::Peers(peers)
            }
            LocalIpcRequest::ListPresence => {
                let list: Vec<_> = self.presence.read().unwrap().values().cloned().collect();
                LocalIpcResponse::Presence(list)
            }
            LocalIpcRequest::UpdateActivity {
                activity,
                status_line,
            } => {
                self.set_local_activity(activity, status_line);
                LocalIpcResponse::Ok
            }
            LocalIpcRequest::ConfigureLlm {
                base_url,
                api_key,
                model,
            } => {
                self.configure_llm(base_url, api_key, model);
                LocalIpcResponse::Ok
            }
            LocalIpcRequest::GetLlmConfig => {
                let cfg = self.llm_config.read().expect("llm_config lock poisoned");
                LocalIpcResponse::LlmConfig {
                    base_url: cfg.base_url.clone(),
                    model: cfg.default_model.clone(),
                    has_api_key: !cfg.api_key.is_empty(),
                }
            }
            LocalIpcRequest::GetRuntimeSettings => {
                LocalIpcResponse::RuntimeSettings(self.runtime_settings())
            }
            LocalIpcRequest::SelectProvider { provider_id, model } => {
                match self.select_provider(&provider_id, model) {
                    Ok(snap) => LocalIpcResponse::RuntimeSettings(snap),
                    Err(message) => LocalIpcResponse::Error(RpcError {
                        code: "PROVIDER_ERROR".into(),
                        message,
                    }),
                }
            }
            LocalIpcRequest::SelectModel { model } => match self.select_model(&model) {
                Ok(snap) => LocalIpcResponse::RuntimeSettings(snap),
                Err(message) => LocalIpcResponse::Error(RpcError {
                    code: "MODEL_ERROR".into(),
                    message,
                }),
            },
            LocalIpcRequest::SetReasoningEffort { effort } => {
                LocalIpcResponse::RuntimeSettings(self.set_reasoning_effort(effort))
            }
            LocalIpcRequest::SetSandboxMode { mode } => {
                LocalIpcResponse::RuntimeSettings(self.set_sandbox_mode(mode))
            }
            LocalIpcRequest::UpsertProvider {
                id,
                name,
                protocol,
                base_url,
                api_key,
                models,
                preset_id,
                make_active,
            } => match self.upsert_provider(
                id,
                name,
                protocol,
                base_url,
                api_key,
                models,
                preset_id,
                make_active,
            ) {
                Ok(snap) => LocalIpcResponse::RuntimeSettings(snap),
                Err(message) => LocalIpcResponse::Error(RpcError {
                    code: "PROVIDER_ERROR".into(),
                    message,
                }),
            },
            LocalIpcRequest::DeleteProvider { id } => match self.delete_provider(&id) {
                Ok(snap) => LocalIpcResponse::RuntimeSettings(snap),
                Err(message) => LocalIpcResponse::Error(RpcError {
                    code: "PROVIDER_ERROR".into(),
                    message,
                }),
            },
            LocalIpcRequest::FetchProviderModels {
                provider_id,
                protocol,
                base_url,
                api_key,
            } => match self
                .fetch_provider_models(provider_id, protocol, base_url, api_key)
                .await
            {
                Ok(models) => LocalIpcResponse::ProviderModels(models),
                Err(message) => LocalIpcResponse::Error(RpcError {
                    code: "PROVIDER_FETCH_ERROR".into(),
                    message,
                }),
            },
            LocalIpcRequest::SelectProject { project_id } => {
                match self.select_project(project_id) {
                    Ok(snap) => LocalIpcResponse::RuntimeSettings(snap),
                    Err(message) => LocalIpcResponse::Error(RpcError {
                        code: "PROJECT_ERROR".into(),
                        message,
                    }),
                }
            }
            LocalIpcRequest::AddProject {
                path,
                name,
                make_active,
            } => match self.add_project(path, name, make_active) {
                Ok(snap) => LocalIpcResponse::RuntimeSettings(snap),
                Err(message) => LocalIpcResponse::Error(RpcError {
                    code: "PROJECT_ERROR".into(),
                    message,
                }),
            },
            LocalIpcRequest::RemoveProject { id } => match self.remove_project(&id) {
                Ok(snap) => LocalIpcResponse::RuntimeSettings(snap),
                Err(message) => LocalIpcResponse::Error(RpcError {
                    code: "PROJECT_ERROR".into(),
                    message,
                }),
            },
            LocalIpcRequest::ListApprovals => {
                let list = self.policy_gate.read().unwrap().list_approvals();
                LocalIpcResponse::Approvals(list)
            }
            LocalIpcRequest::DecideApproval {
                approval_id,
                decision,
            } => match self
                .policy_gate
                .write()
                .unwrap()
                .decide_approval(approval_id, decision)
            {
                Ok(()) => LocalIpcResponse::Ok,
                Err(e) => LocalIpcResponse::Error(RpcError {
                    code: "AUTH_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            LocalIpcRequest::DialRemote {
                peer,
                islands,
                request,
            } => {
                let Some(net) = network else {
                    return LocalIpcResponse::Error(RpcError {
                        code: "NETWORK_OFFLINE".into(),
                        message: "whale network is not running".into(),
                    });
                };
                match net.call_rpc(&peer, &islands, &[], &request).await {
                    Ok(resp) => LocalIpcResponse::RemoteResponse(resp),
                    Err(e) => LocalIpcResponse::Error(RpcError {
                        code: "NET_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
        }
    }

    fn require_capability(&self, peer: &WhaleId, cap: Capability) -> Result<(), AuthError> {
        let gate = self.policy_gate.read().expect("policy gate lock poisoned");
        gate.check(peer, cap).map(|_| ())
    }

    /// Central zero-trust dispatcher for all remote Whale RPCs.
    pub async fn dispatch_remote(&self, peer: WhaleId, req: RpcRequest) -> RpcResponse {
        let required_cap = match &req {
            RpcRequest::Ping | RpcRequest::GetProfile | RpcRequest::PublishPresence { .. } => {
                Capability::Presence
            }
            RpcRequest::RunInference { .. } => Capability::Inference,
            RpcRequest::ListThreads
            | RpcRequest::GetThreadEvents { .. }
            | RpcRequest::SubmitThreadPrompt { .. } => Capability::Collaborate,
            RpcRequest::AddIsland { .. } => Capability::Delegate,
        };

        if let Err(err) = self.require_capability(&peer, required_cap) {
            let _ = self
                .store
                .record_audit(&peer, "rpc.denied", &err.to_string());
            return RpcResponse::Error(RpcError {
                code: "PERMISSION_DENIED".into(),
                message: err.to_string(),
            });
        }

        let _ = self
            .store
            .record_audit(&peer, "rpc.allowed", &format!("{required_cap:?}"));

        match req {
            RpcRequest::Ping => RpcResponse::Pong,
            RpcRequest::GetProfile => RpcResponse::Profile(self.profile()),
            RpcRequest::ListThreads => match self.store.list_threads() {
                Ok(threads) => RpcResponse::Threads(threads),
                Err(e) => RpcResponse::Error(RpcError {
                    code: "STORE_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            RpcRequest::GetThreadEvents { thread_id } => match self.store.load_events(thread_id) {
                Ok(events) => RpcResponse::ThreadEvents(events),
                Err(e) => RpcResponse::Error(RpcError {
                    code: "STORE_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            RpcRequest::SubmitThreadPrompt {
                thread_id,
                prompt,
                images,
            } => {
                let policy = SandboxPolicy::strict(self.worktree_root.clone());
                let harness = self.harness.read().expect("harness lock poisoned").clone();
                match harness
                    .run_turn_with_images(thread_id, peer, prompt, images, &policy)
                    .await
                {
                    Ok(_) => RpcResponse::Ack,
                    Err(e) => RpcResponse::Error(RpcError {
                        code: "HARNESS_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            RpcRequest::RunInference { request } => {
                if !self.profile().offers_inference {
                    return RpcResponse::Error(RpcError {
                        code: "INFERENCE_DISABLED".into(),
                        message: "this whale does not expose inference pool access".into(),
                    });
                }
                let llm = self.llm.read().expect("llm lock poisoned").clone();
                match llm.run_inference_request(&request).await {
                    Ok(resp) => RpcResponse::Inference(resp),
                    Err(e) => RpcResponse::Error(RpcError {
                        code: "LLM_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            RpcRequest::PublishPresence { event } => {
                self.record_remote_presence(event);
                RpcResponse::Ack
            }
            RpcRequest::AddIsland { .. } => RpcResponse::Ack,
        }
    }
}

impl RemoteRpcHandler for WhaleDaemon {
    fn handle(
        &self,
        peer: WhaleId,
        request: RpcRequest,
    ) -> Pin<Box<dyn Future<Output = RpcResponse> + Send + '_>> {
        Box::pin(async move { self.dispatch_remote(peer, request).await })
    }
}

pub fn open_default_store(
    path: Option<&std::path::Path>,
) -> Result<Arc<dyn EventStore>, ServerError> {
    let store = match path {
        Some(p) => SqliteStore::open(p)?,
        None => SqliteStore::open_in_memory()?,
    };
    Ok(Arc::new(store))
}

fn clean_generated_title(raw: &str) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let stripped = first_line
        .trim_start_matches(|c: char| matches!(c, '#' | '*' | '-' | '>' | ' '))
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '*'))
        .trim_end_matches(|c: char| matches!(c, '.' | '。' | '!' | '！' | ':' | '：'))
        .trim();
    let mut out: String = stripped.chars().take(52).collect();
    if stripped.chars().count() > 52 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::RolePreset;

    #[tokio::test]
    async fn enforces_zero_trust_capability_boundary_on_remote_rpcs() {
        let host_key = WhaleKeypair::generate();
        let store = open_default_store(None).unwrap();
        let daemon = WhaleDaemon::new(
            host_key,
            WhaleServerConfig {
                display_name: "lab-gpu-whale".into(),
                accent_color: "#38bdf8".into(),
                worktree_root: std::env::temp_dir(),
                islands: vec![],
                allow_default_relays: false,
                force_relay_only: false,
                offers_inference: false,
                deepseek: DeepSeekConfig::deepseek_api("dummy"),
                runtime_config_path: None,
            },
            store,
        );

        let peer = WhaleKeypair::generate().whale_id();
        daemon.policy_gate().write().unwrap().grant_role(
            peer.clone(),
            RolePreset::InferenceOnly,
            vec![],
            true,
        );

        // Presence RPC allowed.
        let pong = daemon.dispatch_remote(peer.clone(), RpcRequest::Ping).await;
        assert_eq!(pong, RpcResponse::Pong);

        // Collaborate RPC strictly denied for InferenceOnly peer.
        let denied = daemon
            .dispatch_remote(peer, RpcRequest::ListThreads)
            .await;
        match denied {
            RpcResponse::Error(err) => assert_eq!(err.code, "PERMISSION_DENIED"),
            other => panic!("expected PERMISSION_DENIED, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn migrates_legacy_llm_json_and_switches_runtime_settings() {
        let dir = std::env::temp_dir().join(format!("dive-rt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("llm.json");
        let runtime_path = dir.join("runtime.json");

        std::fs::write(
            &legacy_path,
            r#"{"base_url":"http://lab.local:4000/v1","api_key":"sk-test-123","model":"deepseek-flash"}"#,
        )
        .unwrap();

        let make_daemon = || {
            WhaleDaemon::new(
                WhaleKeypair::generate(),
                WhaleServerConfig {
                    display_name: "local-whale".into(),
                    accent_color: "#38bdf8".into(),
                    worktree_root: dir.clone(),
                    islands: vec![],
                    allow_default_relays: false,
                    force_relay_only: false,
                    offers_inference: false,
                    deepseek: DeepSeekConfig::deepseek_api(""),
                    runtime_config_path: Some(runtime_path.clone()),
                },
                open_default_store(None).unwrap(),
            )
        };

        // First boot migrates llm.json -> runtime.json
        let daemon = make_daemon();
        assert!(runtime_path.exists());
        let snap = daemon.runtime_settings();
        assert_eq!(snap.active_provider_id, "lab");
        assert_eq!(snap.active_model, "deepseek-flash");
        assert_eq!(snap.reasoning_effort, ReasoningEffort::Medium);
        assert_eq!(snap.sandbox_mode, SandboxMode::WorktreeOnly);
        assert!(snap.providers.iter().any(|p| p.id == "deepseek"));
        assert!(snap.providers.iter().any(|p| p.id == "ollama"));
        assert!(snap.providers.iter().find(|p| p.id == "lab").unwrap().has_api_key);

        // Switch effort, sandbox, model, and upsert a new provider via IPC.
        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::SetReasoningEffort {
                    effort: ReasoningEffort::High,
                },
            )
            .await;
        assert!(matches!(
            resp,
            LocalIpcResponse::RuntimeSettings(s) if s.reasoning_effort == ReasoningEffort::High
        ));

        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::SetSandboxMode {
                    mode: SandboxMode::FullAccess,
                },
            )
            .await;
        assert!(matches!(
            resp,
            LocalIpcResponse::RuntimeSettings(s) if s.sandbox_mode == SandboxMode::FullAccess
        ));

        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::UpsertProvider {
                    id: String::new(),
                    name: "OpenRouter".into(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "https://openrouter.ai/api/v1/".into(),
                    api_key: Some("sk-or-secret".into()),
                    models: vec!["deepseek/deepseek-r1".into(), "deepseek/deepseek-chat".into()],
                    preset_id: Some("openrouter".into()),
                    make_active: true,
                },
            )
            .await;
        match resp {
            LocalIpcResponse::RuntimeSettings(s) => {
                assert_eq!(s.active_provider_id, "openrouter");
                assert_eq!(s.active_model, "deepseek/deepseek-r1");
            }
            other => panic!("expected RuntimeSettings, got {other:?}"),
        }

        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::SelectModel {
                    model: "deepseek/deepseek-chat".into(),
                },
            )
            .await;
        assert!(matches!(
            resp,
            LocalIpcResponse::RuntimeSettings(s) if s.active_model == "deepseek/deepseek-chat"
        ));

        // Reload from disk and verify everything persisted cleanly.
        let reloaded = make_daemon();
        let persisted = reloaded.runtime_settings();
        assert_eq!(persisted.active_provider_id, "openrouter");
        assert_eq!(persisted.active_model, "deepseek/deepseek-chat");
        assert_eq!(persisted.reasoning_effort, ReasoningEffort::High);
        assert_eq!(persisted.sandbox_mode, SandboxMode::FullAccess);

        // Deleting active provider switches cleanly to first remaining provider.
        let after_del = reloaded.delete_provider("openrouter").unwrap();
        assert_eq!(after_del.active_provider_id, "lab");

        // Project seeding, adding a second project, switching to No Project, and removal.
        assert_eq!(after_del.projects.len(), 1);
        assert!(after_del.active_project_id.is_some());

        let second_proj = dir.join("second-repo");
        std::fs::create_dir_all(&second_proj).unwrap();
        let after_add = reloaded
            .add_project(second_proj.to_string_lossy().into_owned(), None, true)
            .unwrap();
        assert_eq!(after_add.projects.len(), 2);
        assert_eq!(after_add.active_project_id.as_deref(), Some("second-repo"));

        // Switch to "No Project" mode and verify persistence across reload.
        let no_proj = reloaded.select_project(None).unwrap();
        assert_eq!(no_proj.active_project_id, None);
        let reloaded_again = make_daemon();
        assert_eq!(reloaded_again.runtime_settings().active_project_id, None);
        assert_eq!(reloaded_again.runtime_settings().projects.len(), 2);

        let after_rm = reloaded_again.remove_project("second-repo").unwrap();
        assert_eq!(after_rm.projects.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supports_common_preset_anthropic_custom_provider_and_model_discovery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("dive-prov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join("runtime.json");

        // Start a mock OpenAI-compatible `/v1/models` server requiring Bearer auth.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /v1/models"));
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer sk-custom-secret")
            );
            let body = serde_json::json!({
                "data": [
                    {"id": "my-custom-coder-32b"},
                    {"id": "my-custom-fast-7b"}
                ]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let make_daemon = || {
            WhaleDaemon::new(
                WhaleKeypair::generate(),
                WhaleServerConfig {
                    display_name: "local-whale".into(),
                    accent_color: "#38bdf8".into(),
                    worktree_root: dir.clone(),
                    islands: vec![],
                    allow_default_relays: false,
                    force_relay_only: false,
                    offers_inference: false,
                    deepseek: DeepSeekConfig::deepseek_api(""),
                    runtime_config_path: Some(runtime_path.clone()),
                },
                open_default_store(None).unwrap(),
            )
        };

        let daemon = make_daemon();

        // 1. Add common Anthropic preset provider.
        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::UpsertProvider {
                    id: String::new(),
                    name: "Anthropic".into(),
                    protocol: ProviderProtocol::Anthropic,
                    base_url: "https://api.anthropic.com/v1".into(),
                    api_key: Some("sk-ant-test".into()),
                    models: vec![],
                    preset_id: Some("anthropic".into()),
                    make_active: true,
                },
            )
            .await;
        match resp {
            LocalIpcResponse::RuntimeSettings(snap) => {
                assert_eq!(snap.active_provider_id, "anthropic");
                let anth = snap
                    .providers
                    .iter()
                    .find(|p| p.id == "anthropic")
                    .unwrap();
                assert_eq!(anth.protocol, ProviderProtocol::Anthropic);
                assert_eq!(anth.preset_id.as_deref(), Some("anthropic"));
                assert!(anth.has_api_key);
                assert!(!anth.models.is_empty());
            }
            other => panic!("expected RuntimeSettings, got {other:?}"),
        }

        // 2. Add a custom provider with arbitrary base URL.
        let custom_url = format!("http://{addr}/v1");
        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::UpsertProvider {
                    id: String::new(),
                    name: "Lab Gateway".into(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: custom_url.clone(),
                    api_key: Some("sk-custom-secret".into()),
                    models: vec!["placeholder-model".into()],
                    preset_id: None,
                    make_active: false,
                },
            )
            .await;
        let custom_id = match resp {
            LocalIpcResponse::RuntimeSettings(snap) => {
                let p = snap
                    .providers
                    .iter()
                    .find(|p| p.name == "Lab Gateway")
                    .unwrap();
                assert_eq!(p.preset_id, None);
                assert_eq!(p.protocol, ProviderProtocol::OpenAiCompatible);
                p.id.clone()
            }
            other => panic!("expected RuntimeSettings, got {other:?}"),
        };

        // 3. Reject invalid base URLs.
        let bad = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::UpsertProvider {
                    id: String::new(),
                    name: "Broken".into(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "not-a-url".into(),
                    api_key: None,
                    models: vec!["x".into()],
                    preset_id: None,
                    make_active: false,
                },
            )
            .await;
        assert!(matches!(bad, LocalIpcResponse::Error(e) if e.code == "PROVIDER_ERROR"));

        // 4. Fetch models via IPC using saved key (api_key: None, provider_id: Some(custom_id)).
        let fetched = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::FetchProviderModels {
                    provider_id: Some(custom_id.clone()),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: custom_url,
                    api_key: None,
                },
            )
            .await;
        assert_eq!(
            fetched,
            LocalIpcResponse::ProviderModels(vec![
                "my-custom-coder-32b".into(),
                "my-custom-fast-7b".into()
            ])
        );

        // 5. Reload daemon from disk and verify protocol & preset_id persisted.
        let reloaded = make_daemon();
        let snap = reloaded.runtime_settings();
        let anth = snap
            .providers
            .iter()
            .find(|p| p.id == "anthropic")
            .unwrap();
        assert_eq!(anth.protocol, ProviderProtocol::Anthropic);
        assert_eq!(anth.preset_id.as_deref(), Some("anthropic"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

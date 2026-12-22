pub mod acp;
pub mod config;
pub mod ipc;
mod local_ipc;
mod rpc;
pub mod worktree;

pub use acp::AcpSessionManager;
pub use config::{PersistedLlmConfig, PersistedRuntimeConfig, StoredProvider};
pub use dive_llm::DeepSeekConfig;

use chrono::Utc;
use config::{expand_tilde, slugify_id};
use dive_auth::{AuthError, PolicyGate, WhaleKeypair};
use dive_harness::{
    HarnessEngine, ToolRegistry, register_default_tools_with_jobs, register_subagent_tool,
    register_thread_tools, register_web_tools,
};
use dive_llm::{DeepSeekProvider, ModelProvider};
use dive_net::{NetError, NetworkConfig, WhaleNetwork};
use dive_proto::{
    ApprovalDecision, EnvironmentPairingBundle, EnvironmentRoute, IslandEndpoint, OceanId,
    PresenceEvent, ProjectEntry, ProviderProtocol, ReasoningEffort, RuntimeSettingsSnapshot,
    SandboxMode, ThreadId, ThreadSummary, WhaleActivity, WhaleId, WhaleProfile,
    find_provider_preset,
};
use dive_sandbox::{JobRegistry, LocalProcessSandbox};
use dive_store::{EventStore, SqliteStore, StoreError};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Notify;
use tracing::info;
use uuid::Uuid;

pub(crate) fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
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

#[derive(Debug, Clone)]
pub struct RemoteAccessInfo {
    pub listen_addr: std::net::SocketAddr,
    pub auth_token: String,
}

/// Core Whale daemon state shared between local IPC and remote `dive-net` RPC handlers.
/// SECURITY INVARIANT: Every remote request MUST pass through `policy_gate` before touching
/// `llm`, `harness`, `store`, or `sandbox`.
pub struct WhaleDaemon {
    keypair: WhaleKeypair,
    profile: RwLock<WhaleProfile>,
    ocean_id: OceanId,
    islands: RwLock<Vec<IslandEndpoint>>,
    remote_access: RwLock<Option<RemoteAccessInfo>>,
    pub(crate) policy_gate: RwLock<PolicyGate>,
    pub(crate) approval_notify: Arc<Notify>,
    pub(crate) approval_timeout: Duration,
    pub(crate) presence: RwLock<BTreeMap<WhaleId, PresenceEvent>>,
    pub(crate) store: Arc<dyn EventStore>,
    pub(crate) runtime_state: RwLock<PersistedRuntimeConfig>,
    runtime_config_path: Option<PathBuf>,
    pub(crate) llm_config: RwLock<DeepSeekConfig>,
    pub(crate) llm: RwLock<Arc<DeepSeekProvider>>,
    pub(crate) harness: RwLock<Arc<HarnessEngine>>,
    pub(crate) jobs: Arc<JobRegistry>,
    pub(crate) acp_sessions: Arc<AcpSessionManager>,
    pub(crate) active_subagents:
        std::sync::Mutex<std::collections::HashMap<ThreadId, Arc<dive_harness::SubagentRegistry>>>,
    pub(crate) thread_locks:
        std::sync::Mutex<std::collections::HashMap<ThreadId, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) worktree_root: PathBuf,
}

impl std::fmt::Debug for WhaleDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let profile = read_lock(&self.profile);
        f.debug_struct("WhaleDaemon")
            .field("whale_id", &profile.whale_id)
            .field("display_name", &profile.display_name)
            .finish()
    }
}

/// Process-lifetime cached summary of host OS and architecture.
/// Computed once so system prompts remain byte-identical across turns and steps.
pub(crate) fn cached_host_environment_summary() -> &'static str {
    static SUMMARY: OnceLock<String> = OnceLock::new();
    SUMMARY.get_or_init(|| {
        let os_name = match std::env::consts::OS {
            "macos" => "macOS",
            "linux" => "Linux",
            "windows" => "Windows",
            other => other,
        };
        let arch = std::env::consts::ARCH;
        format!("- Host: {os_name}, arch={arch}")
    })
}

pub(crate) fn build_agent_system_prompt(
    worktree_root: Option<&Path>,
    project_rules: Option<&str>,
) -> String {
    let mut prompt = String::from("You are Dive, a coding agent.\n\n## Environment\n");
    prompt.push_str(cached_host_environment_summary());
    if let Some(root) = worktree_root {
        prompt.push_str(&format!(
            "\n- Active working directory (default cwd for all tools — no need to prepend `cd`): `{}`",
            root.display()
        ));
    }
    prompt.push_str(
        "\n\n## Tool & Execution Guidelines\n\
         - Explore workspace files with `find_files`, `search_text` (supports `regex` and `context_lines`), `read_file`, and `list_dir` rather than shell `sed`/`head`/`grep` pipelines.\n\
         - Create new files with `write_file` (instead of shell heredocs) and edit existing files with `edit_file` or atomic `multi_edit` (multiple hunks/files in one call, validated in memory before writing). Prefer `edit_file` / `multi_edit` over ad-hoc `python3` or `sed` shell patching, and over rewriting whole files.\n\
         - Run builds/tests/git via `run_command` (prefer the `command` parameter). For long-running servers, watchers, or slow builds, use `run_in_background: true` with `job_output`, `job_list`, and `job_kill`. Foreground commands still running after `timeout_secs` (default 30s) auto-promote to a background job.\n\
         - Use `todo_write` to track milestones on complex multi-stage tasks; keep it in sync by calling `todo_write` **in parallel** with your next real tool call whenever a milestone completes (zero extra turns — use lightweight `updates: [{\"id\":\"1\",\"status\":\"completed\"},{\"id\":\"2\",\"status\":\"in_progress\"}]` instead of rewriting the full list). Never spend a standalone turn solely on `todo_write` or `job_list` after verification already passes. Use `web_search` / `web_fetch` for external docs or facts not in the local repository.\n\
         - Format web citations as `[Page Title](https://...)` and local file references as `[filename.ext](file:///abs/path#L10-L20)`.\n\n\
         ## Parallelism & Workflow\n\
         - **Batch independent tool calls**: emit independent read-only calls—and independent `write_file`/`edit_file` calls targeting different files—together in the same step so they execute in parallel.\n\
         - **Use `subagent` selectively (avoid overhead on small tasks)**: `subagent` workers share the local workspace directory on disk with a fresh LLM context window. Only spawn subagents for genuinely large, independent multi-module workstreams where parallel context saves real wall time; do **not** delegate quick shell commands, package/asset downloads, or small single-file modules that you can complete directly in 1–2 steps. When delegating parallel `workspace` edits, pass disjoint `files` ownership and avoid repeatedly polling a slow worker once the main thread has already achieved and verified the goal.\n\
         - **External ACP harnesses**: When asked to call or delegate work to another coding harness (`agy`, `pi`, `opencode`, `codex`, `claude`, or any custom ACP command), use the `acp_delegate` tool.\n\
         - **Thread history & context handoff**: Use `thread_read` (with `view: \"activity\"`, `item_id`, and `text_offset`) to inspect another session or recover omitted items referenced in a context handoff; use `thread_list` to find related threads; use `thread_handoff` to prepare portable context packets, fork/merge-back threads, or propose moving this thread; use `worktree_handoff` to move a repository-root thread into a fresh isolated Git worktree.\n\
         - **Stay concise and verification-driven**: prefer clean, minimal, modular changes verified against real build/test feedback; keep progress notes brief during iterative tool calls, and once acceptance checks pass, deliver a concise, direct final summary without redundant essays.",
    );
    if let Some(rules) = project_rules {
        prompt.push_str("\n\n## Project Instructions\n");
        prompt.push_str(rules);
    }
    prompt
}

impl WhaleDaemon {
    fn build_llm_and_harness(
        deepseek: &DeepSeekConfig,
        reasoning_effort: ReasoningEffort,
        context_window: Option<usize>,
        max_output_tokens: Option<u32>,
        store: Arc<dyn EventStore>,
        jobs: Arc<JobRegistry>,
        worktree_root: Option<&Path>,
    ) -> (Arc<DeepSeekProvider>, Arc<HarnessEngine>) {
        let llm = Arc::new(DeepSeekProvider::new(deepseek.clone()));
        let provider: Arc<dyn ModelProvider> = llm.clone();
        let sandbox: Arc<dyn dive_sandbox::SandboxRunner> = Arc::new(LocalProcessSandbox);
        let mut registry = ToolRegistry::new();
        register_default_tools_with_jobs(&mut registry, jobs.clone());
        register_web_tools(&mut registry, provider.clone());
        register_thread_tools(&mut registry, store.clone(), None);
        let subagents = register_subagent_tool(
            &mut registry,
            provider.clone(),
            sandbox.clone(),
            deepseek.default_model.clone(),
            reasoning_effort,
        );
        subagents.set_host_env(cached_host_environment_summary());
        subagents.set_context_window(context_window);
        subagents.set_max_output_tokens(max_output_tokens);

        let harness = Arc::new(
            HarnessEngine::new(
                provider,
                sandbox,
                store,
                registry,
                build_agent_system_prompt(worktree_root, None),
                deepseek.default_model.clone(),
            )
            .with_reasoning_effort(reasoning_effort)
            .with_context_window(context_window)
            .with_max_output_tokens(max_output_tokens)
            .with_job_registry(jobs)
            .with_subagent_registry(subagents),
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

        if should_save && let Some(path) = config.runtime_config_path.as_deref() {
            let _ = runtime_state.save(path);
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

        let jobs = Arc::new(JobRegistry::new());
        let (llm, harness) = Self::build_llm_and_harness(
            &effective_deepseek,
            runtime_state.reasoning_effort,
            Some(runtime_state.active_context_window()),
            runtime_state.active_max_output_tokens(),
            store.clone(),
            jobs.clone(),
            Some(&config.worktree_root),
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
            islands: RwLock::new(config.islands),
            remote_access: RwLock::new(None),
            policy_gate: RwLock::new(PolicyGate::new()),
            approval_notify: Arc::new(Notify::new()),
            approval_timeout: Duration::from_secs(60),
            presence: RwLock::new(initial_presence),
            store,
            runtime_state: RwLock::new(runtime_state),
            runtime_config_path: config.runtime_config_path,
            llm_config: RwLock::new(effective_deepseek),
            llm: RwLock::new(llm),
            harness: RwLock::new(harness),
            jobs,
            acp_sessions: Arc::new(AcpSessionManager::new()),
            active_subagents: std::sync::Mutex::new(std::collections::HashMap::new()),
            thread_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            worktree_root: config.worktree_root,
        }
    }

    /// Directory where Dive stores daemon-managed isolated Git worktrees.
    pub fn managed_worktrees_root(&self) -> PathBuf {
        if let Some(parent) = self.runtime_config_path.as_deref().and_then(Path::parent) {
            parent.join("worktrees")
        } else {
            self.worktree_root.join(".dive").join("worktrees")
        }
    }

    /// Returns the per-thread async mutex used to serialize turns on the same thread so
    /// concurrent local/remote prompts never read stale history or interleave event appends.
    pub(crate) fn thread_turn_lock(&self, thread_id: ThreadId) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.thread_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(thread_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) async fn run_store<T, F>(&self, op: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&dyn EventStore) -> Result<T, StoreError> + Send + 'static,
    {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || op(store.as_ref()))
            .await
            .map_err(|e| format!("store task failed: {e}"))?
            .map_err(|e| e.to_string())
    }

    fn apply_runtime_state(&self, state: &PersistedRuntimeConfig) -> RuntimeSettingsSnapshot {
        let cfg = state.active_deepseek_config();
        let (llm, harness) = Self::build_llm_and_harness(
            &cfg,
            state.reasoning_effort,
            Some(state.active_context_window()),
            state.active_max_output_tokens(),
            self.store.clone(),
            self.jobs.clone(),
            Some(&self.worktree_root),
        );
        *write_lock(&self.llm_config) = cfg;
        *write_lock(&self.llm) = llm;
        *write_lock(&self.harness) = harness;
        write_lock(&self.profile).models = vec![state.active_model.clone()];
        if let Some(path) = &self.runtime_config_path {
            let _ = state.save(path);
        }
        state.snapshot()
    }

    pub fn runtime_settings(&self) -> RuntimeSettingsSnapshot {
        read_lock(&self.runtime_state).snapshot()
    }

    pub fn select_provider(
        &self,
        provider_id: &str,
        model: Option<String>,
    ) -> Result<RuntimeSettingsSnapshot, String> {
        let mut state = write_lock(&self.runtime_state);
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
        Ok(self.apply_runtime_state(&state))
    }

    pub fn select_model(&self, model: &str) -> Result<RuntimeSettingsSnapshot, String> {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return Err("model name cannot be empty".into());
        }
        let mut state = write_lock(&self.runtime_state);
        let active_id = state.active_provider_id.clone();
        if let Some(provider) = state.providers.iter_mut().find(|p| p.id == active_id)
            && !provider.models.iter().any(|m| m == trimmed)
        {
            provider.models.push(trimmed.to_string());
        }
        state.active_model = trimmed.to_string();
        Ok(self.apply_runtime_state(&state))
    }

    pub fn set_reasoning_effort(&self, effort: ReasoningEffort) -> RuntimeSettingsSnapshot {
        let mut state = write_lock(&self.runtime_state);
        state.reasoning_effort = effort;
        self.apply_runtime_state(&state)
    }

    pub fn set_sandbox_mode(&self, mode: SandboxMode) -> RuntimeSettingsSnapshot {
        let mut state = write_lock(&self.runtime_state);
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
        model_protocols: BTreeMap<String, ProviderProtocol>,
        preset_id: Option<String>,
        context_window: Option<u64>,
        max_output_tokens: Option<u32>,
        acp_command: Option<String>,
        acp_args: Vec<String>,
        acp_env: BTreeMap<String, String>,
        make_active: bool,
    ) -> Result<RuntimeSettingsSnapshot, String> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err("provider name cannot be empty".into());
        }

        let normalized_preset_id = preset_id
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty());
        let preset_meta = normalized_preset_id
            .as_deref()
            .and_then(find_provider_preset);

        let resolved_acp_command = if protocol.is_acp() {
            let cmd = acp_command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| preset_meta.as_ref().and_then(|p| p.acp_command.clone()));
            if cmd.is_none() {
                return Err("ACP harness command cannot be empty".into());
            }
            cmd
        } else {
            None
        };
        let resolved_acp_args = if protocol.is_acp() {
            if acp_args.is_empty() && acp_command.as_deref().is_none_or(|c| c.trim().is_empty()) {
                preset_meta
                    .as_ref()
                    .map(|p| p.acp_args.clone())
                    .unwrap_or_default()
            } else {
                acp_args
            }
        } else {
            Vec::new()
        };
        let resolved_acp_env = if protocol.is_acp() {
            acp_env
        } else {
            BTreeMap::new()
        };

        let base_url = if protocol.is_acp() {
            let trimmed = base_url.trim();
            if trimmed.is_empty() {
                format!("acp://{}", resolved_acp_command.as_deref().unwrap_or("agent"))
            } else {
                trimmed.to_string()
            }
        } else {
            let url = base_url.trim().trim_end_matches('/').to_string();
            validate_http_url(&url)?;
            url
        };

        let mut cleaned_models: Vec<String> = Vec::new();
        for m in models {
            let trimmed = m.trim();
            if !trimmed.is_empty() && !cleaned_models.iter().any(|existing| existing == trimmed) {
                cleaned_models.push(trimmed.to_string());
            }
        }

        let mut state = write_lock(&self.runtime_state);
        let existing_ids: Vec<String> = state.providers.iter().map(|p| p.id.clone()).collect();
        let target_id = if id.trim().is_empty() {
            if let Some(ref pid) = normalized_preset_id
                && !existing_ids.iter().any(|e| e == pid)
            {
                pid.clone()
            } else {
                slugify_id(&name, &existing_ids, "provider")
            }
        } else {
            id.trim().to_string()
        };

        let context_window = context_window.filter(|&w| w >= 1024);
        let max_output_tokens = max_output_tokens.filter(|&m| m > 0);
        let default_fallback_model = if protocol.is_acp() {
            "default".to_string()
        } else {
            "deepseek-reasoner".to_string()
        };

        let sanitize_model_protocols =
            |resolved_models: &[String]| -> BTreeMap<String, ProviderProtocol> {
                if protocol.is_acp() {
                    return BTreeMap::new();
                }
                let mut cleaned = BTreeMap::new();
                for (m, proto) in &model_protocols {
                    let trimmed = m.trim();
                    if !trimmed.is_empty()
                        && !proto.is_acp()
                        && *proto != protocol
                        && resolved_models.iter().any(|cand| cand == trimmed)
                    {
                        cleaned.insert(trimmed.to_string(), *proto);
                    }
                }
                cleaned
            };

        let first_model =
            if let Some(existing) = state.providers.iter_mut().find(|p| p.id == target_id) {
                existing.name = name;
                existing.protocol = protocol;
                existing.base_url = base_url;
                existing.context_window = context_window;
                existing.max_output_tokens = max_output_tokens;
                existing.acp_command = resolved_acp_command;
                existing.acp_args = resolved_acp_args;
                existing.acp_env = resolved_acp_env;
                if let Some(pid) = normalized_preset_id {
                    existing.preset_id = Some(pid);
                }
                if let Some(key) = api_key
                    && !key.trim().is_empty()
                {
                    existing.api_key = key.trim().to_string();
                }
                if !cleaned_models.is_empty() {
                    existing.models = cleaned_models;
                } else if existing.models.is_empty() {
                    existing.models = preset_meta
                        .map(|p| p.default_models)
                        .unwrap_or_else(|| vec![default_fallback_model]);
                }
                existing.model_protocols = sanitize_model_protocols(&existing.models);
                existing.models[0].clone()
            } else {
                let new_models = if cleaned_models.is_empty() {
                    preset_meta
                        .as_ref()
                        .map(|p| p.default_models.clone())
                        .unwrap_or_else(|| vec![default_fallback_model])
                } else {
                    cleaned_models
                };
                let cleaned_model_protocols = sanitize_model_protocols(&new_models);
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
                    context_window,
                    max_output_tokens,
                    model_context_windows: BTreeMap::new(),
                    model_protocols: cleaned_model_protocols,
                    acp_command: resolved_acp_command,
                    acp_args: resolved_acp_args,
                    acp_env: resolved_acp_env,
                });
                m0
            };

        if make_active {
            let switching_provider = state.active_provider_id != target_id;
            let still_present = state
                .providers
                .iter()
                .find(|p| p.id == target_id)
                .map(|p| p.models.contains(&state.active_model))
                .unwrap_or(false);
            state.active_provider_id = target_id;
            if switching_provider || !still_present {
                state.active_model = first_model;
            }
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

    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_provider_models(
        &self,
        provider_id: Option<String>,
        protocol: ProviderProtocol,
        base_url: String,
        api_key: Option<String>,
        acp_command: Option<String>,
        acp_args: Vec<String>,
        acp_env: BTreeMap<String, String>,
    ) -> Result<Vec<String>, String> {
        if protocol.is_acp() {
            let (cmd, args, env) = if let Some(c) = acp_command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                (c.to_string(), acp_args, acp_env)
            } else if let Some(pid) = provider_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let st = read_lock(&self.runtime_state);
                let Some(p) = st.providers.iter().find(|p| p.id == pid) else {
                    return Err(format!("ACP provider `{pid}` not found"));
                };
                let c = p
                    .acp_command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("ACP provider `{pid}` has no command configured"))?
                    .to_string();
                (c, p.acp_args.clone(), p.acp_env.clone())
            } else {
                return Err("ACP command is required to probe models".into());
            };
            let spec = dive_acp::AcpAgentSpec::new(cmd)
                .with_args(args)
                .with_env(env)
                .with_cwd(self.worktree_root.clone());
            let probe = dive_acp::AcpClient::probe(
                &spec,
                self.worktree_root.clone(),
                Duration::from_secs(20),
            )
            .await
            .map_err(|e| e.to_string())?;
            let mut models = probe.models;
            if models.is_empty() {
                models.push("default".to_string());
            }
            return Ok(models);
        }

        let base_url = base_url.trim().trim_end_matches('/').to_string();
        validate_http_url(&base_url)?;

        let explicit_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        let resolved_key = if let Some(key) = explicit_key {
            key
        } else if let Some(pid) = provider_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            read_lock(&self.runtime_state)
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
        let discovered = client
            .fetch_models_with_metadata()
            .await
            .map_err(|e| e.to_string())?;
        if let Some(pid) = provider_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut state = write_lock(&self.runtime_state);
            let mut updated = false;
            if let Some(provider) = state.providers.iter_mut().find(|p| p.id == pid) {
                for m in &discovered {
                    if let Some(cw) = m.context_window
                        && provider.model_context_windows.get(&m.id).copied() != Some(cw)
                    {
                        provider.model_context_windows.insert(m.id.clone(), cw);
                        updated = true;
                    }
                }
            }
            if updated && let Some(path) = &self.runtime_config_path {
                let _ = state.save(path);
            }
        }
        Ok(discovered.into_iter().map(|m| m.id).collect())
    }

    pub fn delete_provider(&self, id: &str) -> Result<RuntimeSettingsSnapshot, String> {
        let mut state = write_lock(&self.runtime_state);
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
        let mut state = write_lock(&self.runtime_state);
        if let Some(ref pid) = project_id
            && !state.projects.iter().any(|p| p.id == *pid)
        {
            return Err(format!("project `{pid}` not found"));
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

        let mut state = write_lock(&self.runtime_state);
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
            let id = slugify_id(&derived_name, &existing_ids, "item");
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
        let mut state = write_lock(&self.runtime_state);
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
        let mut state = write_lock(&self.runtime_state);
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
        let profile = read_lock(&self.profile).clone();
        write_lock(&self.presence).insert(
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
        write_lock(&self.presence).insert(event.profile.whale_id.clone(), event);
    }

    pub fn add_island(&self, island: IslandEndpoint) {
        let mut list = write_lock(&self.islands);
        if !list.iter().any(|existing| existing.url == island.url) {
            list.push(island);
        }
    }

    pub fn islands(&self) -> Vec<IslandEndpoint> {
        read_lock(&self.islands).clone()
    }

    pub fn set_remote_access(&self, listen_addr: std::net::SocketAddr, auth_token: String) {
        *write_lock(&self.remote_access) = Some(RemoteAccessInfo {
            listen_addr,
            auth_token,
        });
    }

    pub fn remote_listen_addr(&self) -> Option<String> {
        read_lock(&self.remote_access)
            .as_ref()
            .map(|info| info.listen_addr.to_string())
    }

    /// Build a multi-route pairing bundle for connecting desktop clients to this Whale daemon.
    pub fn remote_pairing_bundle(&self) -> EnvironmentPairingBundle {
        let profile = self.profile();
        let islands = self.islands();
        let remote = read_lock(&self.remote_access).clone();
        let mut routes = Vec::new();
        let mut next_prio: u32 = 0;
        let mut auth_token = None;

        if let Some(info) = remote {
            auth_token = Some(info.auth_token);
            let port = info.listen_addr.port();
            if info.listen_addr.ip().is_unspecified() {
                let discovered = discover_host_ipv4_addrs();
                for (idx, (label, ip)) in discovered.into_iter().enumerate() {
                    routes.push(EnvironmentRoute::tcp(
                        format!("tcp-{}", idx + 1),
                        label,
                        format!("{ip}:{port}"),
                        next_prio,
                    ));
                    next_prio += 1;
                }
                if routes.is_empty() {
                    routes.push(EnvironmentRoute::tcp(
                        "tcp-local",
                        "Direct",
                        format!("127.0.0.1:{port}"),
                        next_prio,
                    ));
                    next_prio += 1;
                }
            } else {
                let label = classify_ipv4_label(info.listen_addr.ip());
                routes.push(EnvironmentRoute::tcp(
                    "tcp-1",
                    label,
                    info.listen_addr.to_string(),
                    next_prio,
                ));
                next_prio += 1;
            }
        }

        if !islands.is_empty() || routes.is_empty() {
            routes.push(EnvironmentRoute::ocean_p2p(
                "ocean-p2p",
                "Ocean P2P",
                profile.whale_id.clone(),
                islands,
                next_prio,
            ));
        }

        EnvironmentPairingBundle {
            name: profile.display_name,
            whale_id: Some(profile.whale_id),
            auth_token,
            routes,
        }
    }

    pub fn decide_approval(
        &self,
        approval_id: Uuid,
        decision: ApprovalDecision,
    ) -> Result<(), AuthError> {
        write_lock(&self.policy_gate).decide_approval(approval_id, decision)?;
        self.approval_notify.notify_waiters();
        Ok(())
    }

    pub fn whale_id(&self) -> WhaleId {
        self.keypair.whale_id()
    }

    pub fn profile(&self) -> WhaleProfile {
        read_lock(&self.profile).clone()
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
            project_root: None,
            worktree_branch: None,
            managed_worktree: false,
            shared_in_ocean,
            pinned: false,
            archived: false,
            parent_thread_id: None,
            snoozed_until: None,
            last_provider_id: None,
            last_model: None,
            created_at: now,
            updated_at: now,
        };
        self.store.upsert_thread(&summary)?;
        Ok(summary)
    }
}

fn classify_ipv4_label(ip: std::net::IpAddr) -> &'static str {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            if octets[0] == 100 && (64..=127).contains(&octets[1]) {
                "Tailscale"
            } else if v4.is_private() {
                "LAN"
            } else if v4.is_loopback() {
                "Loopback"
            } else {
                "Public"
            }
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() {
                "Loopback"
            } else {
                "Direct IPv6"
            }
        }
    }
}

/// Best-effort discovery of non-loopback IPv4 addresses (LAN / Tailscale / public) without extra crates.
fn discover_host_ipv4_addrs() -> Vec<(&'static str, std::net::Ipv4Addr)> {
    let mut found: Vec<std::net::Ipv4Addr> = Vec::new();
    // 1. Primary outbound interface via UDP socket connect trick (no packets sent).
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(std::net::SocketAddr::V4(local)) = sock.local_addr()
        && !local.ip().is_loopback()
        && !local.ip().is_unspecified()
    {
        found.push(*local.ip());
    }
    // 2. Check Tailscale CLI if available so Tailscale CGNAT route is included automatically.
    if let Ok(out) = std::process::Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Ok(ip) = line.trim().parse::<std::net::Ipv4Addr>()
                && !found.contains(&ip)
            {
                found.push(ip);
            }
        }
    }
    // Sort LAN before Tailscale before Public for fast local-first default ordering.
    let mut labeled: Vec<(&'static str, std::net::Ipv4Addr)> = found
        .into_iter()
        .map(|ip| (classify_ipv4_label(std::net::IpAddr::V4(ip)), ip))
        .collect();
    labeled.sort_by_key(|(lbl, _)| match *lbl {
        "LAN" => 0,
        "Tailscale" => 1,
        "Public" => 2,
        _ => 3,
    });
    labeled
}

fn validate_http_url(base_url: &str) -> Result<(), String> {
    if base_url.is_empty() {
        return Err("provider base URL cannot be empty".into());
    }
    match url::Url::parse(base_url) {
        Ok(parsed)
            if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() =>
        {
            Ok(())
        }
        _ => Err(format!(
            "provider base URL must be a valid http:// or https:// URL: `{base_url}`"
        )),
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

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use dive_llm::{CompletionRequest, LlmError};
    use dive_proto::{
        InferenceResponse, LocalIpcRequest, LocalIpcResponse, RolePreset, RpcRequest, RpcResponse,
        ThreadEvent, ToolCall,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_daemon(dir: PathBuf, runtime_config_path: Option<PathBuf>) -> WhaleDaemon {
        WhaleDaemon::new(
            WhaleKeypair::generate(),
            WhaleServerConfig {
                display_name: "local-whale".into(),
                accent_color: "#38bdf8".into(),
                worktree_root: dir,
                islands: vec![],
                allow_default_relays: false,
                force_relay_only: false,
                offers_inference: false,
                deepseek: DeepSeekConfig::deepseek_api(""),
                runtime_config_path,
            },
            open_default_store(None).unwrap(),
        )
    }

    #[tokio::test]
    async fn enforces_zero_trust_capability_boundary_on_remote_rpcs() {
        let daemon = test_daemon(std::env::temp_dir(), None);
        let peer = WhaleKeypair::generate().whale_id();
        daemon.policy_gate().write().unwrap().grant_role(
            peer.clone(),
            RolePreset::InferenceOnly,
            vec![],
            true,
        );

        let pong = daemon.dispatch_remote(peer.clone(), RpcRequest::Ping).await;
        assert_eq!(pong, RpcResponse::Pong);

        let denied = daemon.dispatch_remote(peer, RpcRequest::ListThreads).await;
        match denied {
            RpcResponse::Error(err) => assert_eq!(err.code, "PERMISSION_DENIED"),
            other => panic!("expected PERMISSION_DENIED, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn enforces_repo_scope_and_host_tool_approval_on_remote_collaborator() {
        struct OneToolProvider(AtomicUsize);

        #[async_trait]
        impl ModelProvider for OneToolProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<InferenceResponse, LlmError> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(InferenceResponse {
                        model: "mock".into(),
                        content: String::new(),
                        reasoning_content: None,
                        reasoning_signature: None,
                        tool_calls: vec![ToolCall {
                            id: "call_1".into(),
                            name: "list_dir".into(),
                            arguments_json: r#"{"path":"."}"#.into(),
                        }],
                        prompt_cache_hit_tokens: None,
                        usage: None,
                        finish_reason: None,
                    })
                } else {
                    let tool_out = req
                        .messages
                        .last()
                        .map(|m| m.content.clone())
                        .unwrap_or_default();
                    Ok(InferenceResponse {
                        model: "mock".into(),
                        content: format!("final:{tool_out}"),
                        reasoning_content: None,
                        reasoning_signature: None,
                        tool_calls: vec![],
                        prompt_cache_hit_tokens: None,
                        usage: None,
                        finish_reason: None,
                    })
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("dive-sec-{}", Uuid::new_v4()));
        let allowed_wt = dir.join("allowed-repo");
        let denied_wt = dir.join("secret-repo");
        std::fs::create_dir_all(&allowed_wt).unwrap();
        std::fs::create_dir_all(&denied_wt).unwrap();
        std::fs::write(allowed_wt.join("hello.rs"), "fn main() {}").unwrap();

        let daemon = Arc::new(test_daemon(allowed_wt.clone(), None));
        let peer = WhaleKeypair::generate().whale_id();
        daemon.policy_gate().write().unwrap().grant_role(
            peer.clone(),
            RolePreset::Collaborator,
            vec!["allowed-repo".into()],
            true,
        );

        // 1. Thread in unauthorized repo must be denied by check_repo_access.
        let secret_thread = daemon
            .create_thread(
                "secret",
                Some(denied_wt.to_string_lossy().into_owned()),
                true,
            )
            .unwrap();
        let denied_resp = daemon
            .dispatch_remote(
                peer.clone(),
                RpcRequest::GetThreadEvents {
                    thread_id: secret_thread.id,
                },
            )
            .await;
        assert!(matches!(denied_resp, RpcResponse::Error(e) if e.code == "PERMISSION_DENIED"));

        // 2. Authorized repo triggers host tool approval; approving lets tool run, denying blocks it.
        let ok_thread = daemon
            .create_thread("ok", Some(allowed_wt.to_string_lossy().into_owned()), true)
            .unwrap();

        let mut registry = ToolRegistry::new();
        register_default_tools_with_jobs(&mut registry, daemon.jobs.clone());
        let mock_harness = Arc::new(HarnessEngine::new(
            Arc::new(OneToolProvider(AtomicUsize::new(0))),
            Arc::new(LocalProcessSandbox),
            daemon.store().clone(),
            registry,
            "test",
            "mock",
        ));
        *write_lock(&daemon.harness) = mock_harness;

        let d_bg = daemon.clone();
        let p_bg = peer.clone();
        let tid = ok_thread.id;
        let rpc_task = tokio::spawn(async move {
            d_bg.dispatch_remote(
                p_bg,
                RpcRequest::SubmitThreadPrompt {
                    thread_id: tid,
                    prompt: "list files".into(),
                    images: vec![],
                    files: vec![],
                },
            )
            .await
        });

        // Wait briefly for approval request to appear, then deny it.
        let approval_id = loop {
            let list = read_lock(&daemon.policy_gate).list_approvals();
            if let Some((req, _)) = list.first() {
                break req.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        daemon
            .decide_approval(approval_id, ApprovalDecision::Denied)
            .unwrap();

        let resp = rpc_task.await.unwrap();
        assert_eq!(resp, RpcResponse::Ack);

        let events = daemon.store().load_events(ok_thread.id).unwrap();
        let denied_tool = events.iter().any(|ev| {
            matches!(
                ev,
                ThreadEvent::ToolCompleted { result, .. }
                    if result.is_error && result.output.contains("Host denied")
            )
        });
        assert!(
            denied_tool,
            "expected host-denied tool result in thread events"
        );

        // 3. AddIsland registers island instead of silent no-op.
        let delegate = WhaleKeypair::generate().whale_id();
        daemon.policy_gate().write().unwrap().grant_role(
            delegate.clone(),
            RolePreset::TrustedDelegate,
            vec![],
            false,
        );
        let island = IslandEndpoint {
            name: "edge".into(),
            url: url::Url::parse("https://island.example.com").unwrap(),
            region: None,
        };
        assert_eq!(
            daemon
                .dispatch_remote(
                    delegate,
                    RpcRequest::AddIsland {
                        ocean_id: OceanId::new(),
                        island,
                    },
                )
                .await,
            RpcResponse::Ack
        );
        assert_eq!(daemon.islands().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn migrates_legacy_llm_json_and_switches_runtime_settings() {
        let dir = std::env::temp_dir().join(format!("dive-rt-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("llm.json");
        let runtime_path = dir.join("runtime.json");

        std::fs::write(
            &legacy_path,
            r#"{"base_url":"http://proxy.example.local:4000/v1","api_key":"sk-test-123","model":"deepseek-reasoner"}"#,
        )
        .unwrap();

        let make_daemon = || test_daemon(dir.clone(), Some(runtime_path.clone()));

        let daemon = make_daemon();
        assert!(runtime_path.exists());
        let snap = daemon.runtime_settings();
        assert_eq!(snap.active_provider_id, "proxy");
        assert_eq!(snap.active_model, "deepseek-reasoner");
        assert_eq!(snap.reasoning_effort, ReasoningEffort::Medium);
        assert_eq!(snap.sandbox_mode, SandboxMode::WorktreeOnly);
        assert!(snap.providers.iter().any(|p| p.id == "deepseek"));
        assert!(!snap.providers.iter().any(|p| p.id == "ollama"));
        assert!(
            snap.providers
                .iter()
                .find(|p| p.id == "proxy")
                .unwrap()
                .has_api_key
        );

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
                    models: vec![
                        "deepseek/deepseek-r1".into(),
                        "deepseek/deepseek-chat".into(),
                    ],
                    model_protocols: BTreeMap::new(),
                    preset_id: Some("openrouter".into()),
                    context_window: Some(200_000),
                    max_output_tokens: Some(32_768),
                    acp_command: None,
                    acp_args: vec![],
                    acp_env: BTreeMap::new(),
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

        let reloaded = make_daemon();
        let persisted = reloaded.runtime_settings();
        assert_eq!(persisted.active_provider_id, "openrouter");
        assert_eq!(persisted.active_model, "deepseek/deepseek-chat");
        assert_eq!(persisted.reasoning_effort, ReasoningEffort::High);
        assert_eq!(persisted.sandbox_mode, SandboxMode::FullAccess);

        let after_del = reloaded.delete_provider("openrouter").unwrap();
        assert_eq!(after_del.active_provider_id, "proxy");
        assert_eq!(after_del.projects.len(), 1);
        assert!(after_del.active_project_id.is_some());

        let second_proj = dir.join("second-repo");
        std::fs::create_dir_all(&second_proj).unwrap();
        let after_add = reloaded
            .add_project(second_proj.to_string_lossy().into_owned(), None, true)
            .unwrap();
        assert_eq!(after_add.projects.len(), 2);
        assert_eq!(after_add.active_project_id.as_deref(), Some("second-repo"));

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

        let dir = std::env::temp_dir().join(format!("dive-prov-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join("runtime.json");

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
                    {"id": "my-custom-coder-32b", "context_length": 1_048_576},
                    {"id": "my-custom-fast-7b", "context_window": 262_144}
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

        let make_daemon = || test_daemon(dir.clone(), Some(runtime_path.clone()));
        let daemon = make_daemon();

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
                    model_protocols: BTreeMap::new(),
                    preset_id: Some("anthropic".into()),
                    context_window: None,
                    max_output_tokens: None,
                    acp_command: None,
                    acp_args: vec![],
                    acp_env: BTreeMap::new(),
                    make_active: true,
                },
            )
            .await;
        match resp {
            LocalIpcResponse::RuntimeSettings(snap) => {
                assert_eq!(snap.active_provider_id, "anthropic");
                let anth = snap.providers.iter().find(|p| p.id == "anthropic").unwrap();
                assert_eq!(anth.protocol, ProviderProtocol::Anthropic);
                assert_eq!(anth.preset_id.as_deref(), Some("anthropic"));
                assert!(anth.has_api_key);
                assert!(!anth.models.is_empty());
            }
            other => panic!("expected RuntimeSettings, got {other:?}"),
        }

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
                    model_protocols: BTreeMap::new(),
                    preset_id: None,
                    context_window: None,
                    max_output_tokens: None,
                    acp_command: None,
                    acp_args: vec![],
                    acp_env: BTreeMap::new(),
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
                    model_protocols: BTreeMap::new(),
                    preset_id: None,
                    context_window: None,
                    max_output_tokens: None,
                    acp_command: None,
                    acp_args: vec![],
                    acp_env: BTreeMap::new(),
                    make_active: false,
                },
            )
            .await;
        assert!(matches!(bad, LocalIpcResponse::Error(e) if e.code == "PROVIDER_ERROR"));

        let fetched = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::FetchProviderModels {
                    provider_id: Some(custom_id.clone()),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: custom_url,
                    api_key: None,
                    acp_command: None,
                    acp_args: vec![],
                    acp_env: BTreeMap::new(),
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

        let reloaded = make_daemon();
        let snap = reloaded.runtime_settings();
        let custom = snap.providers.iter().find(|p| p.id == custom_id).unwrap();
        assert_eq!(
            custom.resolve_context_window("my-custom-coder-32b"),
            1_048_576
        );
        assert_eq!(custom.resolve_context_window("my-custom-fast-7b"), 262_144);
        let anth = snap.providers.iter().find(|p| p.id == "anthropic").unwrap();
        assert_eq!(anth.protocol, ProviderProtocol::Anthropic);
        assert_eq!(anth.preset_id.as_deref(), Some("anthropic"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_prompt_injects_environment_worktree_and_tool_guidance() {
        let wt = PathBuf::from("/tmp/sample-dive-project");
        let prompt = build_agent_system_prompt(Some(&wt), Some("Always run cargo test."));
        assert!(prompt.contains("Active working directory"));
        assert!(prompt.contains("/tmp/sample-dive-project"));
        assert!(prompt.contains("Host:"));
        assert!(prompt.contains("multi_edit"));
        assert!(prompt.contains("subagent"));
        assert!(prompt.contains("run_in_background"));
        assert!(prompt.contains("acp_delegate"));
        assert!(prompt.contains("Always run cargo test."));
    }

    #[tokio::test]
    async fn persists_preset_and_custom_acp_providers_in_runtime_json() {
        let dir = std::env::temp_dir().join(format!("dive-acp-prov-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join("runtime.json");
        let make_daemon = || test_daemon(dir.clone(), Some(runtime_path.clone()));
        let daemon = make_daemon();

        // Add built-in `opencode` ACP preset
        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::UpsertProvider {
                    id: String::new(),
                    name: "OpenCode (ACP)".into(),
                    protocol: ProviderProtocol::Acp,
                    base_url: String::new(),
                    api_key: None,
                    models: vec![],
                    model_protocols: BTreeMap::new(),
                    preset_id: Some("opencode".into()),
                    context_window: None,
                    max_output_tokens: None,
                    acp_command: None,
                    acp_args: vec![],
                    acp_env: BTreeMap::new(),
                    make_active: true,
                },
            )
            .await;
        match resp {
            LocalIpcResponse::RuntimeSettings(snap) => {
                assert_eq!(snap.active_provider_id, "opencode");
                let oc = snap.providers.iter().find(|p| p.id == "opencode").unwrap();
                assert_eq!(oc.protocol, ProviderProtocol::Acp);
                assert_eq!(oc.acp_command.as_deref(), Some("opencode"));
                assert_eq!(oc.acp_args, vec!["acp".to_string()]);
                assert_eq!(oc.models, vec!["default".to_string()]);
            }
            other => panic!("expected RuntimeSettings, got {other:?}"),
        }

        // Add an arbitrary custom ACP harness (e.g. npx adapter)
        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::UpsertProvider {
                    id: String::new(),
                    name: "My Custom Harness".into(),
                    protocol: ProviderProtocol::Acp,
                    base_url: String::new(),
                    api_key: None,
                    models: vec!["fast".into()],
                    model_protocols: BTreeMap::new(),
                    preset_id: None,
                    context_window: None,
                    max_output_tokens: None,
                    acp_command: Some("npx".into()),
                    acp_args: vec!["-y".into(), "@example/custom-acp".into()],
                    acp_env: BTreeMap::from([("FOO".into(), "bar".into())]),
                    make_active: false,
                },
            )
            .await;
        assert!(matches!(resp, LocalIpcResponse::RuntimeSettings(_)));

        // Reload from runtime.json and confirm ACP config survives restart
        let reloaded = make_daemon();
        let snap = reloaded.runtime_settings();
        let custom = snap
            .providers
            .iter()
            .find(|p| p.name == "My Custom Harness")
            .unwrap();
        assert_eq!(custom.protocol, ProviderProtocol::Acp);
        assert_eq!(custom.acp_command.as_deref(), Some("npx"));
        assert_eq!(
            custom.acp_args,
            vec!["-y".to_string(), "@example/custom-acp".to_string()]
        );
        assert_eq!(custom.acp_env.get("FOO").map(String::as_str), Some("bar"));

        let resolved = (reloaded.configured_acp_agent_resolver())();
        assert!(resolved.iter().any(|a| a.id == "opencode"));
        assert!(resolved.iter().any(|a| a.name == "My Custom Harness"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn remote_tcp_requires_auth_and_manages_providers_and_p2p_control_acl() {
        let dir = std::env::temp_dir().join(format!("dive-remote-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = open_default_store(None).unwrap();
        let daemon = Arc::new(WhaleDaemon::new(
            WhaleKeypair::generate(),
            WhaleServerConfig {
                display_name: "remote-gpu-box".into(),
                accent_color: "#38bdf8".into(),
                worktree_root: dir.clone(),
                islands: vec![],
                allow_default_relays: false,
                force_relay_only: false,
                offers_inference: false,
                deepseek: DeepSeekConfig::custom(
                    "https://api.deepseek.com/v1",
                    "",
                    "deepseek-reasoner",
                ),
                runtime_config_path: Some(dir.join("runtime.json")),
            },
            store,
        ));

        let token = "test-super-secret-token-xyz".to_string();
        let (addr, handle) = crate::ipc::spawn_tcp_ipc_server(
            "127.0.0.1:0".parse().unwrap(),
            token.clone(),
            daemon.clone(),
            Arc::new(RwLock::new(None)),
        )
        .unwrap();
        let addr_str = addr.to_string();

        // 1. Unauthenticated TCP request must be rejected.
        let unauth = crate::ipc::call_tcp_ipc(&addr_str, None, &LocalIpcRequest::Ping)
            .await
            .unwrap();
        assert!(matches!(
            unauth,
            LocalIpcResponse::Error(ref e) if e.code == "UNAUTHORIZED"
        ));

        // 2. Wrong token must be rejected.
        let bad = crate::ipc::call_tcp_ipc(&addr_str, Some("wrong-token"), &LocalIpcRequest::Ping)
            .await
            .unwrap();
        assert!(matches!(
            bad,
            LocalIpcResponse::Error(ref e) if e.code == "UNAUTHORIZED"
        ));

        // 3. Valid token succeeds for Ping, Status, PairingInfo, and remote provider management.
        let pong = crate::ipc::call_tcp_ipc(&addr_str, Some(&token), &LocalIpcRequest::Ping)
            .await
            .unwrap();
        assert_eq!(pong, LocalIpcResponse::Pong);

        let pairing = crate::ipc::call_tcp_ipc(
            &addr_str,
            Some(&token),
            &LocalIpcRequest::GetRemotePairingInfo,
        )
        .await
        .unwrap();
        match pairing {
            LocalIpcResponse::RemotePairingInfo(bundle) => {
                assert_eq!(bundle.name, "remote-gpu-box");
                assert_eq!(bundle.auth_token.as_deref(), Some(token.as_str()));
                assert_eq!(bundle.routes.len(), 1);
                assert!(matches!(
                    bundle.routes[0].kind,
                    dive_proto::RouteKind::Tcp { .. }
                ));
                let uri = bundle.encode_uri().unwrap();
                let decoded = EnvironmentPairingBundle::decode_uri(&uri).unwrap();
                assert_eq!(decoded.name, "remote-gpu-box");
            }
            other => panic!("expected RemotePairingInfo, got {other:?}"),
        }

        let upserted = crate::ipc::call_tcp_ipc(
            &addr_str,
            Some(&token),
            &LocalIpcRequest::UpsertProvider {
                id: String::new(),
                name: "Remote OpenRouter".into(),
                protocol: ProviderProtocol::OpenAiCompatible,
                base_url: "https://openrouter.ai/api/v1".into(),
                api_key: Some("sk-or-test".into()),
                models: vec!["openai/gpt-4.1".into()],
                model_protocols: BTreeMap::new(),
                preset_id: Some("openrouter".into()),
                context_window: Some(200_000),
                max_output_tokens: Some(16_384),
                acp_command: None,
                acp_args: vec![],
                acp_env: BTreeMap::new(),
                make_active: true,
            },
        )
        .await
        .unwrap();
        match upserted {
            LocalIpcResponse::RuntimeSettings(snap) => {
                assert_eq!(snap.active_provider_id, "openrouter");
                assert_eq!(snap.active_model, "openai/gpt-4.1");
                let p = snap.providers.iter().find(|p| p.id == "openrouter").unwrap();
                assert!(p.has_api_key);
                assert_eq!(p.context_window, Some(200_000));
            }
            other => panic!("expected RuntimeSettings, got {other:?}"),
        }

        // 4. Ocean P2P RpcRequest::Control requires Capability::Delegate in PolicyGate.
        let guest = WhaleKeypair::generate().whale_id();
        let denied = daemon
            .dispatch_remote(
                guest.clone(),
                RpcRequest::Control {
                    request: Box::new(LocalIpcRequest::GetRuntimeSettings),
                },
            )
            .await;
        assert!(matches!(
            denied,
            RpcResponse::Error(ref e) if e.code == "PERMISSION_DENIED"
        ));

        write_lock(&daemon.policy_gate).grant_role(
            guest.clone(),
            RolePreset::TrustedDelegate,
            vec![],
            false,
        );
        let allowed = daemon
            .dispatch_remote(
                guest,
                RpcRequest::Control {
                    request: Box::new(LocalIpcRequest::GetRuntimeSettings),
                },
            )
            .await;
        match allowed {
            RpcResponse::Control(inner) => match *inner {
                LocalIpcResponse::RuntimeSettings(snap) => {
                    assert_eq!(snap.active_provider_id, "openrouter");
                }
                other => panic!("expected RuntimeSettings, got {other:?}"),
            },
            other => panic!("expected RpcResponse::Control, got {other:?}"),
        }

        handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persists_and_routes_per_model_protocol_overrides() {
        let dir = std::env::temp_dir().join(format!("dive-model-proto-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join("runtime.json");

        let make_daemon = || test_daemon(dir.clone(), Some(runtime_path.clone()));
        let daemon = make_daemon();

        let mut overrides = BTreeMap::new();
        overrides.insert("gpt-6.3-astra".into(), ProviderProtocol::OpenAiResponses);
        // Same as provider default -> should be sanitized out.
        overrides.insert("deepseek-flash".into(), ProviderProtocol::Anthropic);
        // Not in models list -> should be sanitized out.
        overrides.insert("orphan-model".into(), ProviderProtocol::OpenAiCompatible);
        // ACP cannot be used as an HTTP model override -> should be sanitized out.
        overrides.insert("claude-sonnet-5-6".into(), ProviderProtocol::Acp);

        let resp = daemon
            .handle_local_ipc(
                None,
                LocalIpcRequest::UpsertProvider {
                    id: String::new(),
                    name: "ModelHub".into(),
                    protocol: ProviderProtocol::Anthropic,
                    base_url: "https://llm.modelhub.online/v1".into(),
                    api_key: Some("sk-mh".into()),
                    models: vec![
                        "deepseek-flash".into(),
                        "gpt-6.3-astra".into(),
                        "claude-sonnet-5-6".into(),
                    ],
                    model_protocols: overrides,
                    preset_id: None,
                    context_window: None,
                    max_output_tokens: None,
                    acp_command: None,
                    acp_args: vec![],
                    acp_env: BTreeMap::new(),
                    make_active: true,
                },
            )
            .await;

        let provider_id = match resp {
            LocalIpcResponse::RuntimeSettings(snap) => {
                let p = snap.providers.iter().find(|p| p.name == "ModelHub").unwrap();
                assert_eq!(p.protocol, ProviderProtocol::Anthropic);
                assert_eq!(p.model_protocols.len(), 1);
                assert_eq!(
                    p.model_protocols.get("gpt-6.3-astra"),
                    Some(&ProviderProtocol::OpenAiResponses)
                );
                assert_eq!(
                    p.protocol_for_model("deepseek-flash"),
                    ProviderProtocol::Anthropic
                );
                assert_eq!(
                    p.protocol_for_model("gpt-6.3-astra"),
                    ProviderProtocol::OpenAiResponses
                );
                p.id.clone()
            }
            other => panic!("expected RuntimeSettings, got {other:?}"),
        };

        // Active model starts as deepseek-flash -> Anthropic
        assert_eq!(
            read_lock(&daemon.runtime_state)
                .active_deepseek_config()
                .protocol,
            ProviderProtocol::Anthropic
        );

        // Switching to gpt-6.3-astra routes via OpenAiResponses
        let _ = daemon
            .select_provider(&provider_id, Some("gpt-6.3-astra".into()))
            .unwrap();
        assert_eq!(
            read_lock(&daemon.runtime_state)
                .active_deepseek_config()
                .protocol,
            ProviderProtocol::OpenAiResponses
        );

        // Survives daemon reload from runtime.json
        let reloaded = make_daemon();
        let snap = reloaded.runtime_settings();
        let p = snap.providers.iter().find(|p| p.id == provider_id).unwrap();
        assert_eq!(
            p.protocol_for_model("gpt-6.3-astra"),
            ProviderProtocol::OpenAiResponses
        );
        assert_eq!(
            read_lock(&reloaded.runtime_state)
                .active_deepseek_config()
                .protocol,
            ProviderProtocol::OpenAiResponses
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

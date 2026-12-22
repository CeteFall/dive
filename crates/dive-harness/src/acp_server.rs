//! Core ACP v1 Agent Server (`CoreAcpBackend`) built directly on `dive-harness`.
//!
//! Exposes Dive's model-facing core (`ModelProvider` + `SandboxRunner` + `EventStore` +
//! `HarnessEngine`) as a first-class ACP v1 Agent so any external harness or editor
//! (Zed, T3 Code, OpenCode, Claude/Codex orchestrators, another Dive instance, etc.)
//! can invoke Dive over stdio or any async stream.

use crate::subagent::register_subagent_tool;
use crate::thread_tools::register_thread_tools;
use crate::tools::{register_default_tools_with_jobs, register_web_tools};
use crate::{CancelSignal, HarnessEngine, HarnessError, ToolRegistry};
use async_trait::async_trait;
use chrono::Utc;
use dive_acp::schema as acp;
use dive_acp::{
    AcpAgentBackend, AcpAgentServer, AcpError, AcpUpdateEmitter, ProtocolVersion,
    prompt_blocks_to_dive, turn_chunk_to_acp_updates,
};
use dive_llm::ModelProvider;
use dive_proto::{
    ReasoningEffort, SandboxMode, ThreadEvent, ThreadId, ThreadSummary, TurnStreamChunk, WhaleId,
};
use dive_sandbox::{JobRegistry, SandboxPolicy, SandboxRunner};
use dive_store::EventStore;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;

/// Hook invoked by `CoreAcpBackend` to resolve a `(ModelProvider, context_window, max_output_tokens)`
/// for a requested model ID (allows `dive-server` to switch across multiple configured providers).
pub type ModelResolver = Arc<
    dyn Fn(&str) -> Option<(Arc<dyn ModelProvider>, Option<usize>, Option<u32>)> + Send + Sync,
>;

/// Configuration for [`CoreAcpBackend`].
#[derive(Clone)]
pub struct CoreAcpConfig {
    pub agent_name: String,
    pub agent_title: String,
    pub agent_version: String,
    pub whale_id: WhaleId,
    pub default_model: String,
    pub available_models: Vec<String>,
    pub default_reasoning_effort: ReasoningEffort,
    pub default_sandbox_mode: SandboxMode,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<u32>,
    pub system_prompt_builder: Arc<dyn Fn(&Path) -> String + Send + Sync>,
    pub model_resolver: Option<ModelResolver>,
}

impl CoreAcpConfig {
    pub fn new(whale_id: WhaleId, default_model: impl Into<String>) -> Self {
        let model = default_model.into();
        Self {
            agent_name: "dive".to_string(),
            agent_title: "Dive Core Harness".to_string(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            whale_id,
            available_models: vec![model.clone()],
            default_model: model,
            default_reasoning_effort: ReasoningEffort::Medium,
            default_sandbox_mode: SandboxMode::WorktreeOnly,
            context_window: None,
            max_output_tokens: None,
            system_prompt_builder: Arc::new(|cwd| {
                format!(
                    "You are Dive, a coding agent running over ACP.\nActive working directory: `{}`",
                    cwd.display()
                )
            }),
            model_resolver: None,
        }
    }
}

#[derive(Clone)]
struct AcpSessionState {
    thread_id: ThreadId,
    cwd: PathBuf,
    sandbox_mode: SandboxMode,
    model: String,
    reasoning_effort: ReasoningEffort,
    lock: Arc<tokio::sync::Mutex<()>>,
}

/// Layer-2 ACP v1 Agent backend wrapping Dive's core model-facing harness.
pub struct CoreAcpBackend {
    provider: Arc<dyn ModelProvider>,
    sandbox: Arc<dyn SandboxRunner>,
    store: Arc<dyn EventStore>,
    jobs: Arc<JobRegistry>,
    config: CoreAcpConfig,
    sessions: Mutex<HashMap<String, AcpSessionState>>,
    active_cancels: Mutex<HashMap<String, CancelSignal>>,
}

impl CoreAcpBackend {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        sandbox: Arc<dyn SandboxRunner>,
        store: Arc<dyn EventStore>,
        jobs: Arc<JobRegistry>,
        config: CoreAcpConfig,
    ) -> Self {
        Self {
            provider,
            sandbox,
            store,
            jobs,
            config,
            sessions: Mutex::new(HashMap::new()),
            active_cancels: Mutex::new(HashMap::new()),
        }
    }

    /// Serve this core harness as an ACP v1 Agent over `stdin` / `stdout`.
    pub async fn serve_stdio(self: Arc<Self>) -> Result<(), AcpError> {
        AcpAgentServer::new(self).serve_stdio().await
    }

    /// Serve this core harness as an ACP v1 Agent over arbitrary async reader/writer streams.
    pub async fn serve_io<R, W>(self: Arc<Self>, reader: R, writer: W) -> Result<(), AcpError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        AcpAgentServer::new(self).serve_io(reader, writer).await
    }

    fn mode_state(current: SandboxMode) -> acp::SessionModeState {
        let modes = vec![
            acp::SessionMode::new("worktree", "Worktree")
                .description("Confined to active working directory with host secret scrubbing."),
            acp::SessionMode::new("read_only", "Read-only")
                .description("Inspect files only; blocks writes and shell execution."),
            acp::SessionMode::new("full_access", "Full Access")
                .description("Unrestricted host filesystem and command execution."),
        ];
        acp::SessionModeState::new(sandbox_mode_to_id(current), modes)
    }

    fn config_options(&self, state: &AcpSessionState) -> Vec<acp::SessionConfigOption> {
        let mut model_list = self.config.available_models.clone();
        if !model_list.contains(&state.model) {
            model_list.insert(0, state.model.clone());
        }
        let model_opts: Vec<acp::SessionConfigSelectOption> = model_list
            .into_iter()
            .map(|m| acp::SessionConfigSelectOption::new(m.clone(), m))
            .collect();
        let model_cfg = acp::SessionConfigOption::select(
            "model",
            "Model",
            state.model.clone(),
            model_opts,
        )
        .category(acp::SessionConfigOptionCategory::Model)
        .description("Underlying LLM model used by Dive Core Harness");

        let effort_opts: Vec<acp::SessionConfigSelectOption> = ReasoningEffort::ALL
            .into_iter()
            .map(|e| acp::SessionConfigSelectOption::new(effort_to_id(e), e.label()))
            .collect();
        let effort_cfg = acp::SessionConfigOption::select(
            "reasoning_effort",
            "Reasoning Effort",
            effort_to_id(state.reasoning_effort),
            effort_opts,
        )
        .category(acp::SessionConfigOptionCategory::ThoughtLevel)
        .description("Reasoning depth requested from the model provider");

        vec![model_cfg, effort_cfg]
    }

    fn get_or_hydrate_session(
        &self,
        session_id: &acp::SessionId,
    ) -> Result<AcpSessionState, acp::Error> {
        let key = session_id.0.as_ref();
        if let Ok(guard) = self.sessions.lock()
            && let Some(existing) = guard.get(key)
        {
            return Ok(existing.clone());
        }
        let uuid = Uuid::parse_str(key)
            .map_err(|_| acp::Error::session_not_found(session_id.clone()))?;
        let thread_id = ThreadId(uuid);
        let summary = self
            .store
            .get_thread(thread_id)
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?
            .ok_or_else(|| acp::Error::session_not_found(session_id.clone()))?;
        let cwd = summary
            .worktree
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let state = AcpSessionState {
            thread_id,
            cwd,
            sandbox_mode: self.config.default_sandbox_mode,
            model: self.config.default_model.clone(),
            reasoning_effort: self.config.default_reasoning_effort,
            lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        if let Ok(mut guard) = self.sessions.lock() {
            guard.insert(key.to_string(), state.clone());
        }
        Ok(state)
    }

    fn build_harness_for_session(&self, state: &AcpSessionState) -> (SandboxPolicy, HarnessEngine) {
        let (provider, ctx_win, max_out) = self
            .config
            .model_resolver
            .as_ref()
            .and_then(|resolver| resolver(&state.model))
            .unwrap_or_else(|| {
                (
                    self.provider.clone(),
                    self.config.context_window,
                    self.config.max_output_tokens,
                )
            });

        let policy = match state.sandbox_mode {
            SandboxMode::ReadOnly => SandboxPolicy::read_only(state.cwd.clone()),
            SandboxMode::WorktreeOnly => SandboxPolicy::strict(state.cwd.clone()),
            SandboxMode::FullAccess => SandboxPolicy::full_access(state.cwd.clone()),
        };

        let mut registry = ToolRegistry::new();
        register_default_tools_with_jobs(&mut registry, self.jobs.clone());
        register_web_tools(&mut registry, provider.clone());
        register_thread_tools(&mut registry, self.store.clone(), None);
        let subagents = register_subagent_tool(
            &mut registry,
            provider.clone(),
            self.sandbox.clone(),
            state.model.clone(),
            state.reasoning_effort,
        );
        subagents.set_parent_store(self.store.clone());
        subagents.set_context_window(ctx_win);
        subagents.set_max_output_tokens(max_out);

        let system_prompt = (self.config.system_prompt_builder)(&state.cwd);
        let engine = HarnessEngine::new(
            provider,
            self.sandbox.clone(),
            self.store.clone(),
            registry,
            system_prompt,
            state.model.clone(),
        )
        .with_reasoning_effort(state.reasoning_effort)
        .with_context_window(ctx_win)
        .with_max_output_tokens(max_out)
        .with_job_registry(self.jobs.clone())
        .with_subagent_registry(subagents);

        (policy, engine)
    }
}

#[async_trait]
impl AcpAgentBackend for CoreAcpBackend {
    async fn initialize(
        &self,
        _req: acp::InitializeRequest,
    ) -> Result<acp::InitializeResponse, acp::Error> {
        let caps = acp::AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(
                acp::PromptCapabilities::new()
                    .image(true)
                    .embedded_context(true),
            )
            .session_capabilities(
                acp::SessionCapabilities::new()
                    .list(acp::SessionListCapabilities::new())
                    .resume(acp::SessionResumeCapabilities::new())
                    .delete(acp::SessionDeleteCapabilities::new())
                    .title(acp::SessionTitleCapabilities::new())
                    .close(acp::SessionCloseCapabilities::new()),
            );

        let info = acp::Implementation::new(
            self.config.agent_name.clone(),
            self.config.agent_version.clone(),
        )
        .title(self.config.agent_title.clone());

        Ok(acp::InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(caps)
            .agent_info(info))
    }

    async fn new_session(
        &self,
        req: acp::NewSessionRequest,
    ) -> Result<acp::NewSessionResponse, acp::Error> {
        let thread_id = ThreadId::new();
        let now = Utc::now();
        let cwd = if req.cwd.as_os_str().is_empty() {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        } else {
            req.cwd
        };
        let summary = ThreadSummary {
            id: thread_id,
            title: "ACP Session".to_string(),
            worktree: Some(cwd.display().to_string()),
            project_root: None,
            worktree_branch: None,
            managed_worktree: false,
            shared_in_ocean: false,
            pinned: false,
            archived: false,
            parent_thread_id: None,
            snoozed_until: None,
            last_provider_id: None,
            last_model: None,
            created_at: now,
            updated_at: now,
        };
        self.store
            .upsert_thread(&summary)
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;

        let session_id_str = thread_id.0.to_string();
        let state = AcpSessionState {
            thread_id,
            cwd,
            sandbox_mode: self.config.default_sandbox_mode,
            model: self.config.default_model.clone(),
            reasoning_effort: self.config.default_reasoning_effort,
            lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        let config_options = self.config_options(&state);
        let modes = Self::mode_state(state.sandbox_mode);
        if let Ok(mut guard) = self.sessions.lock() {
            guard.insert(session_id_str.clone(), state);
        }

        Ok(acp::NewSessionResponse::new(session_id_str)
            .modes(modes)
            .config_options(config_options))
    }

    async fn load_session(
        &self,
        req: acp::LoadSessionRequest,
        emitter: AcpUpdateEmitter,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        let mut state = self.get_or_hydrate_session(&req.session_id)?;
        if !req.cwd.as_os_str().is_empty() {
            state.cwd = req.cwd;
            if let Ok(mut guard) = self.sessions.lock() {
                guard.insert(req.session_id.0.to_string(), state.clone());
            }
        }

        let events = self
            .store
            .load_events(state.thread_id)
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;

        // Per ACP spec, `session/load` replays prior transcript turns as `session/update`.
        for ev in &events {
            match ev {
                ThreadEvent::UserMessage { content, .. } => {
                    let _ = emitter.emit(
                        req.session_id.clone(),
                        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                            acp::ContentBlock::Text(acp::TextContent::new(content.clone())),
                        )),
                    );
                }
                ThreadEvent::AssistantMessage {
                    content,
                    reasoning_summary,
                    ..
                } => {
                    if let Some(r) = reasoning_summary.as_deref()
                        && !r.is_empty()
                    {
                        let _ = emitter.emit(
                            req.session_id.clone(),
                            acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
                                acp::ContentBlock::Text(acp::TextContent::new(r)),
                            )),
                        );
                    }
                    if !content.is_empty() {
                        let _ = emitter.emit(
                            req.session_id.clone(),
                            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                                acp::ContentBlock::Text(acp::TextContent::new(content.clone())),
                            )),
                        );
                    }
                }
                ThreadEvent::ToolInvoked { call, .. } => {
                    for upd in turn_chunk_to_acp_updates(&TurnStreamChunk::ToolInvoked(call.clone()))
                    {
                        let _ = emitter.emit(req.session_id.clone(), upd);
                    }
                }
                ThreadEvent::ToolCompleted { result, .. } => {
                    for upd in
                        turn_chunk_to_acp_updates(&TurnStreamChunk::ToolCompleted(result.clone()))
                    {
                        let _ = emitter.emit(req.session_id.clone(), upd);
                    }
                }
                ThreadEvent::Compacted { .. }
                | ThreadEvent::SubagentUpdated { .. }
                | ThreadEvent::ContextHandoff { .. } => {}
            }
        }

        Ok(acp::LoadSessionResponse::new()
            .modes(Self::mode_state(state.sandbox_mode))
            .config_options(self.config_options(&state)))
    }

    async fn resume_session(
        &self,
        req: acp::ResumeSessionRequest,
    ) -> Result<acp::ResumeSessionResponse, acp::Error> {
        let mut state = self.get_or_hydrate_session(&req.session_id)?;
        if !req.cwd.as_os_str().is_empty() {
            state.cwd = req.cwd;
            if let Ok(mut guard) = self.sessions.lock() {
                guard.insert(req.session_id.0.to_string(), state.clone());
            }
        }
        Ok(acp::ResumeSessionResponse::new()
            .modes(Self::mode_state(state.sandbox_mode))
            .config_options(self.config_options(&state)))
    }

    async fn list_sessions(
        &self,
        req: acp::ListSessionsRequest,
    ) -> Result<acp::ListSessionsResponse, acp::Error> {
        let threads = self
            .store
            .list_threads()
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        let sessions: Vec<acp::SessionInfo> = threads
            .into_iter()
            .filter_map(|t| {
                let cwd = t
                    .worktree
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                if let Some(filter_cwd) = req.cwd.as_ref()
                    && cwd != *filter_cwd
                {
                    return None;
                }
                Some(
                    acp::SessionInfo::new(t.id.0.to_string(), cwd)
                        .title(t.title)
                        .updated_at(t.updated_at.to_rfc3339()),
                )
            })
            .collect();
        Ok(acp::ListSessionsResponse::new(sessions))
    }

    async fn delete_session(
        &self,
        req: acp::DeleteSessionRequest,
    ) -> Result<acp::DeleteSessionResponse, acp::Error> {
        let key = req.session_id.0.as_ref();
        if let Ok(mut guard) = self.sessions.lock() {
            guard.remove(key);
        }
        if let Ok(uuid) = Uuid::parse_str(key) {
            let _ = self.store.delete_thread(ThreadId(uuid));
        }
        Ok(acp::DeleteSessionResponse::new())
    }

    async fn set_session_title(
        &self,
        req: acp::SetSessionTitleRequest,
    ) -> Result<acp::SetSessionTitleResponse, acp::Error> {
        let state = self.get_or_hydrate_session(&req.session_id)?;
        let title = if req.title.trim().is_empty() {
            "ACP Session".to_string()
        } else {
            req.title
        };
        self.store
            .rename_thread(state.thread_id, &title)
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        Ok(acp::SetSessionTitleResponse::new(title))
    }

    async fn close_session(
        &self,
        req: acp::CloseSessionRequest,
    ) -> Result<acp::CloseSessionResponse, acp::Error> {
        let _ = self.cancel(req.session_id.clone()).await;
        if let Ok(mut guard) = self.sessions.lock() {
            guard.remove(req.session_id.0.as_ref());
        }
        Ok(acp::CloseSessionResponse::new())
    }

    async fn set_session_mode(
        &self,
        req: acp::SetSessionModeRequest,
    ) -> Result<acp::SetSessionModeResponse, acp::Error> {
        let mode = parse_sandbox_mode_id(req.mode_id.0.as_ref())
            .ok_or_else(|| acp::Error::invalid_params().data("unknown modeId"))?;
        let mut state = self.get_or_hydrate_session(&req.session_id)?;
        state.sandbox_mode = mode;
        if let Ok(mut guard) = self.sessions.lock() {
            guard.insert(req.session_id.0.to_string(), state);
        }
        Ok(acp::SetSessionModeResponse::new())
    }

    async fn set_session_config_option(
        &self,
        req: acp::SetSessionConfigOptionRequest,
    ) -> Result<acp::SetSessionConfigOptionResponse, acp::Error> {
        let mut state = self.get_or_hydrate_session(&req.session_id)?;
        let Some(val) = req.value.as_value_id() else {
            return Err(acp::Error::invalid_params().data("expected string option value"));
        };
        match req.config_id.0.as_ref() {
            "model" => {
                let next_model = val.0.trim();
                if next_model.is_empty() {
                    return Err(acp::Error::invalid_params().data("model cannot be empty"));
                }
                state.model = next_model.to_string();
            }
            "reasoning_effort" => {
                let effort = parse_effort_id(val.0.as_ref())
                    .ok_or_else(|| acp::Error::invalid_params().data("unknown reasoning_effort"))?;
                state.reasoning_effort = effort;
            }
            other => {
                return Err(acp::Error::invalid_params().data(format!("unknown configId: {other}")));
            }
        }
        let updated_opts = self.config_options(&state);
        if let Ok(mut guard) = self.sessions.lock() {
            guard.insert(req.session_id.0.to_string(), state);
        }
        Ok(acp::SetSessionConfigOptionResponse::new(updated_opts))
    }

    async fn prompt(
        &self,
        req: acp::PromptRequest,
        emitter: AcpUpdateEmitter,
    ) -> Result<acp::PromptResponse, acp::Error> {
        let state = self.get_or_hydrate_session(&req.session_id)?;
        let (prompt, images, files) = prompt_blocks_to_dive(&req.prompt);

        let _turn_guard = state.lock.lock().await;
        // Re-read state after acquiring lock in case mode/model changed while queued.
        let fresh_state = self.get_or_hydrate_session(&req.session_id)?;
        let (policy, engine) = self.build_harness_for_session(&fresh_state);

        let cancel = CancelSignal::new();
        let sid_key = req.session_id.0.to_string();
        if let Ok(mut map) = self.active_cancels.lock() {
            map.insert(sid_key.clone(), cancel.clone());
        }

        let sid_emit = req.session_id.clone();
        let res = engine
            .run_turn_cancellable(
                fresh_state.thread_id,
                self.config.whale_id.clone(),
                prompt,
                images,
                files,
                &policy,
                None,
                Some(&cancel),
                &move |chunk| {
                    let _ = emitter.emit_turn_chunk(&sid_emit, &chunk);
                },
            )
            .await;

        if let Ok(mut map) = self.active_cancels.lock() {
            map.remove(&sid_key);
        }

        match res {
            Ok(_) => Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            Err(HarnessError::Cancelled) => Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
            Err(HarnessError::MaxStepsExceeded(_)) => {
                Ok(acp::PromptResponse::new(acp::StopReason::MaxTurnRequests))
            }
            Err(err) => Err(acp::Error::internal_error().data(err.to_string())),
        }
    }

    async fn cancel(&self, session_id: acp::SessionId) -> Result<(), acp::Error> {
        if let Ok(map) = self.active_cancels.lock()
            && let Some(sig) = map.get(session_id.0.as_ref())
        {
            sig.cancel();
        }
        Ok(())
    }
}

fn sandbox_mode_to_id(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::ReadOnly => "read_only",
        SandboxMode::WorktreeOnly => "worktree",
        SandboxMode::FullAccess => "full_access",
    }
}

fn parse_sandbox_mode_id(raw: &str) -> Option<SandboxMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read_only" | "readonly" | "plan" => Some(SandboxMode::ReadOnly),
        "worktree" | "worktree_only" | "default" | "accept_edits" | "accept-edits" => {
            Some(SandboxMode::WorktreeOnly)
        }
        "full_access" | "full-access" | "auto" | "bypass" => Some(SandboxMode::FullAccess),
        _ => None,
    }
}

fn effort_to_id(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "off",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Max => "max",
    }
}

fn parse_effort_id(raw: &str) -> Option<ReasoningEffort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(ReasoningEffort::Off),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "max" | "xhigh" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_acp::{AcpClient, NoopAcpClientHandler};
    use dive_llm::{CompletionRequest, LlmError, StreamDelta};
    use dive_proto::{InferenceResponse, TokenUsage};
    use dive_sandbox::LocalProcessSandbox;
    use dive_store::SqliteStore;

    struct StaticMockProvider {
        reply: String,
    }

    #[async_trait]
    impl ModelProvider for StaticMockProvider {
        async fn complete(&self, req: &CompletionRequest) -> Result<InferenceResponse, LlmError> {
            Ok(InferenceResponse {
                model: req.model.clone(),
                content: self.reply.clone(),
                reasoning_content: Some("mock reasoning".into()),
                reasoning_signature: None,
                tool_calls: vec![],
                prompt_cache_hit_tokens: None,
                usage: Some(TokenUsage {
                    prompt_tokens: 12,
                    completion_tokens: 6,
                    cache_hit_tokens: 0,
                    duration_ms: 5,
                }),
                finish_reason: Some("stop".into()),
            })
        }

        async fn complete_stream(
            &self,
            req: &CompletionRequest,
            on_delta: &(dyn Fn(StreamDelta) + Send + Sync),
        ) -> Result<InferenceResponse, LlmError> {
            on_delta(StreamDelta::Reasoning("mock reasoning".into()));
            on_delta(StreamDelta::Content(self.reply.clone()));
            self.complete(req).await
        }
    }

    #[tokio::test]
    async fn core_acp_backend_full_session_lifecycle() {
        let store: Arc<dyn EventStore> = Arc::new(SqliteStore::open_in_memory().unwrap());
        let provider: Arc<dyn ModelProvider> = Arc::new(StaticMockProvider {
            reply: "Hello from Dive Core over ACP!".into(),
        });
        let sandbox: Arc<dyn SandboxRunner> = Arc::new(LocalProcessSandbox);
        let jobs = Arc::new(JobRegistry::new());
        let cfg = CoreAcpConfig::new(WhaleId::from_public_key_bytes(&[1u8; 32]), "mock-model");
        let backend = Arc::new(CoreAcpBackend::new(provider, sandbox, store, jobs, cfg));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (c_read, c_write) = tokio::io::split(client_io);
        let (s_read, s_write) = tokio::io::split(server_io);

        let srv = tokio::spawn(backend.serve_io(s_read, s_write));
        let client = AcpClient::connect_io(c_read, c_write, Arc::new(NoopAcpClientHandler));

        let init = client.initialize().await.unwrap();
        assert_eq!(init.agent_info.as_ref().unwrap().name, "dive");
        assert!(init.agent_capabilities.load_session);

        let sess = client.new_session(std::env::temp_dir()).await.unwrap();
        assert!(sess.modes.is_some());
        assert!(sess.config_options.as_ref().is_some_and(|v| v.len() == 2));

        // Switch mode & reasoning effort via ACP
        client
            .set_mode(sess.session_id.clone(), "read_only")
            .await
            .unwrap();
        let cfg_resp = client
            .set_config_option(sess.session_id.clone(), "reasoning_effort", "high")
            .await
            .unwrap();
        assert_eq!(cfg_resp.config_options.len(), 2);

        // Prompt and verify streamed reasoning + content
        let mut thoughts = String::new();
        let mut answer = String::new();
        let outcome = client
            .prompt_streaming(
                &sess.session_id,
                vec![acp::ContentBlock::Text(acp::TextContent::new("hi dive"))],
                |upd| match upd {
                    acp::SessionUpdate::AgentThoughtChunk(c) => {
                        if let acp::ContentBlock::Text(t) = c.content {
                            thoughts.push_str(&t.text);
                        }
                    }
                    acp::SessionUpdate::AgentMessageChunk(c) => {
                        if let acp::ContentBlock::Text(t) = c.content {
                            answer.push_str(&t.text);
                        }
                    }
                    _ => {}
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome.stop_reason, acp::StopReason::EndTurn);
        assert_eq!(thoughts, "mock reasoning");
        assert_eq!(answer, "Hello from Dive Core over ACP!");

        // Verify session/list returns the created session
        let listed = client.list_sessions(None).await.unwrap();
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].session_id, sess.session_id);

        client.shutdown().await;
        srv.await.unwrap().unwrap();
    }
}

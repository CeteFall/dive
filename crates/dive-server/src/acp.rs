//! Layer-3 ACP runtime integration for `dive-server`.
//!
//! Provides:
//! 1. [`AcpSessionManager`]: manages persistent external ACP harness sessions (e.g. `agy`, `pi`,
//!    `opencode`, `codex`, `claude`, `gemini`, `dive-acp`, or arbitrary custom commands) per Dive
//!    thread, translating live ACP `session/update` notifications into Dive `TurnStreamChunk`s and
//!    persisting them as durable SQLite `ThreadEvent`s.
//! 2. [`WhaleDaemon::build_core_acp_backend`]: exposes `WhaleDaemon`'s model-facing core harness
//!    (with all configured HTTP providers/models, persistent threads, worktrees, tools, and
//!    subagents) as a standard ACP v1 Agent server (`dive acp`).
//! 3. [`WhaleDaemon::configured_acp_agent_resolver`]: supplies configured ACP agents from
//!    `runtime.json` to `dive-harness`'s `acp_delegate` tool.

use crate::{StoredProvider, WhaleDaemon, read_lock};
use chrono::Utc;
use dive_acp::schema as acp;
use dive_acp::{
    AcpAgentSpec, AcpClient, AcpTurnTranslator, dive_prompt_to_acp_blocks,
};
use dive_harness::{
    AcpAgentResolver, CancelSignal, ConfiguredAcpAgent, CoreAcpBackend, CoreAcpConfig,
    ModelResolver, SandboxAcpClientHandler,
};
use dive_llm::{DeepSeekConfig, DeepSeekProvider, ModelProvider};
use dive_proto::{
    FileAttachment, ImageAttachment, LocalIpcResponse, ReasoningEffort, SandboxMode, ThreadEvent,
    ThreadId, TurnId, TurnStreamChunk, WhaleId,
};
use dive_sandbox::{LocalProcessSandbox, SandboxPolicy};
use dive_store::EventStore;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, warn};

type SessionKey = (ThreadId, String);

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionSignature {
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    sandbox_mode: SandboxMode,
}

struct ActiveAcpSession {
    client: Arc<AcpClient>,
    session_id: acp::SessionId,
    sig: SessionSignature,
    supports_images: bool,
    supports_embedded_context: bool,
    last_model: Option<String>,
}

/// Manages live external ACP subprocess sessions keyed by `(ThreadId, provider_id)`.
#[derive(Default)]
pub struct AcpSessionManager {
    sessions: Mutex<HashMap<SessionKey, ActiveAcpSession>>,
}

impl AcpSessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evict and shut down any external ACP sessions bound to `thread_id`.
    pub async fn evict_thread(&self, thread_id: ThreadId) {
        let removed: Vec<ActiveAcpSession> = {
            let mut map = self.sessions.lock().await;
            let keys: Vec<SessionKey> = map
                .keys()
                .filter(|(tid, _)| *tid == thread_id)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for sess in removed {
            if let Ok(client) = Arc::try_unwrap(sess.client) {
                client.shutdown().await;
            }
        }
    }

    /// Evict and shut down any external ACP sessions bound to `provider_id`.
    pub async fn evict_provider(&self, provider_id: &str) {
        let removed: Vec<ActiveAcpSession> = {
            let mut map = self.sessions.lock().await;
            let keys: Vec<SessionKey> = map
                .keys()
                .filter(|(_, pid)| pid == provider_id)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for sess in removed {
            if let Ok(client) = Arc::try_unwrap(sess.client) {
                client.shutdown().await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn(
        &self,
        store: Arc<dyn EventStore>,
        whale_id: WhaleId,
        thread_id: ThreadId,
        provider: &StoredProvider,
        requested_model: &str,
        cwd: PathBuf,
        sandbox_mode: SandboxMode,
        prompt: String,
        images: Vec<ImageAttachment>,
        files: Vec<FileAttachment>,
        tx: tokio::sync::mpsc::UnboundedSender<LocalIpcResponse>,
        cancel: Option<CancelSignal>,
    ) -> Result<String, String> {
        let cmd = provider
            .acp_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("ACP provider `{}` has no command configured", provider.name))?
            .to_string();

        let turn_id = TurnId::new();
        let user_ev = ThreadEvent::UserMessage {
            thread_id,
            turn_id,
            author: whale_id,
            content: prompt.clone(),
            images: images.clone(),
            files: files.clone(),
            timestamp: Utc::now(),
        };
        {
            let store_clone = store.clone();
            tokio::task::spawn_blocking(move || store_clone.append_event(thread_id, &user_ev))
                .await
                .map_err(|e| format!("store worker failed: {e}"))?
                .map_err(|e| e.to_string())?;
        }

        let sig = SessionSignature {
            command: cmd.clone(),
            args: provider.acp_args.clone(),
            env: provider.acp_env.clone(),
            cwd: cwd.clone(),
            sandbox_mode,
        };
        let key = (thread_id, provider.id.clone());

        let (client, session_id, supports_images, supports_embedded_context, prev_model) =
            self.get_or_create_session(key.clone(), sig).await?;

        // Best-effort model selection when user picks a specific model (other than "default").
        let normalized_model = requested_model.trim();
        if !normalized_model.is_empty()
            && !normalized_model.eq_ignore_ascii_case("default")
            && prev_model.as_deref() != Some(normalized_model)
        {
            if let Err(err) = client
                .set_config_option(session_id.clone(), "model", normalized_model)
                .await
            {
                debug!(%err, model = normalized_model, "ACP agent ignored model config option");
            } else {
                let mut map = self.sessions.lock().await;
                if let Some(entry) = map.get_mut(&key) {
                    entry.last_model = Some(normalized_model.to_string());
                }
            }
        }

        let _ = tx.send(LocalIpcResponse::StreamChunk {
            thread_id,
            chunk: TurnStreamChunk::StepStarted { step: 1 },
        });

        let blocks = dive_prompt_to_acp_blocks(
            &prompt,
            &images,
            &files,
            supports_images,
            supports_embedded_context,
        );

        let cancel_task = cancel.as_ref().map(|sig| {
            let sig_clone = sig.clone();
            let client_clone = client.clone();
            let sid_clone = session_id.clone();
            tokio::spawn(async move {
                sig_clone.cancelled().await;
                let _ = client_clone.cancel(sid_clone);
            })
        });

        let mut translator = AcpTurnTranslator::new(thread_id, turn_id);
        let mut pending_events: Vec<ThreadEvent> = Vec::new();
        let prompt_res = client
            .prompt_streaming(&session_id, blocks, |upd| {
                let (chunks, evs) = translator.on_update(&upd);
                for chunk in chunks {
                    let _ = tx.send(LocalIpcResponse::StreamChunk { thread_id, chunk });
                }
                pending_events.extend(evs);
            })
            .await;

        if let Some(h) = cancel_task {
            h.abort();
        }

        let was_cancelled = cancel.as_ref().is_some_and(CancelSignal::is_cancelled)
            || matches!(
                prompt_res,
                Ok(ref out) if out.stop_reason == acp::StopReason::Cancelled
            );

        let (closing_chunks, closing_events) = translator.finalize_open_tools(was_cancelled);
        for chunk in closing_chunks {
            let _ = tx.send(LocalIpcResponse::StreamChunk { thread_id, chunk });
        }
        pending_events.extend(closing_events);

        // Persist all collected tool events before assistant message.
        if !pending_events.is_empty() {
            let store_clone = store.clone();
            let evs_to_write = pending_events;
            let _ = tokio::task::spawn_blocking(move || {
                for ev in &evs_to_write {
                    let _ = store_clone.append_event(thread_id, ev);
                }
            })
            .await;
        }

        match prompt_res {
            Ok(_) => {
                let answer = translator.answer().to_string();
                let reasoning_summary = translator.reasoning();
                let usage = translator.usage();

                if !answer.is_empty() || reasoning_summary.is_some() || !was_cancelled {
                    let assistant_ev = ThreadEvent::AssistantMessage {
                        thread_id,
                        turn_id,
                        content: answer.clone(),
                        reasoning_summary,
                        usage,
                        timestamp: Utc::now(),
                    };
                    let store_clone = store.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        store_clone.append_event(thread_id, &assistant_ev)
                    })
                    .await;
                }

                if was_cancelled {
                    Err("turn cancelled".to_string())
                } else {
                    Ok(answer)
                }
            }
            Err(err) => {
                warn!(%err, provider = %provider.id, "ACP session turn failed; evicting session");
                // Evict broken session so the next turn spawns a fresh subprocess.
                let removed = {
                    let mut map = self.sessions.lock().await;
                    map.remove(&key)
                };
                if let Some(sess) = removed
                    && let Ok(c) = Arc::try_unwrap(sess.client)
                {
                    c.shutdown().await;
                }
                if was_cancelled {
                    Err("turn cancelled".to_string())
                } else {
                    Err(format!("ACP agent `{}` error: {err}", provider.name))
                }
            }
        }
    }

    async fn get_or_create_session(
        &self,
        key: SessionKey,
        sig: SessionSignature,
    ) -> Result<(Arc<AcpClient>, acp::SessionId, bool, bool, Option<String>), String> {
        let stale = {
            let mut map = self.sessions.lock().await;
            if let Some(existing) = map.get(&key) {
                if existing.sig == sig && existing.client.is_alive() {
                    return Ok((
                        existing.client.clone(),
                        existing.session_id.clone(),
                        existing.supports_images,
                        existing.supports_embedded_context,
                        existing.last_model.clone(),
                    ));
                }
                map.remove(&key)
            } else {
                None
            }
        };

        if let Some(old) = stale
            && let Ok(c) = Arc::try_unwrap(old.client)
        {
            c.shutdown().await;
        }

        let policy = match sig.sandbox_mode {
            SandboxMode::ReadOnly => SandboxPolicy::read_only(sig.cwd.clone()),
            SandboxMode::WorktreeOnly => SandboxPolicy::strict(sig.cwd.clone()),
            SandboxMode::FullAccess => SandboxPolicy::full_access(sig.cwd.clone()),
        };
        let handler = Arc::new(SandboxAcpClientHandler::new(policy));
        let spec = AcpAgentSpec::new(&sig.command)
            .with_args(sig.args.clone())
            .with_env(sig.env.clone())
            .with_cwd(sig.cwd.clone());

        let client = AcpClient::spawn(&spec, handler)
            .await
            .map_err(|e| format!("failed to launch ACP harness `{}`: {e}", sig.command))?;

        let init = match client.initialize().await {
            Ok(resp) => resp,
            Err(err) => {
                client.shutdown().await;
                return Err(format!("ACP initialize failed for `{}`: {err}", sig.command));
            }
        };

        let sess = match client.new_session(sig.cwd.clone()).await {
            Ok(resp) => resp,
            Err(err) => {
                client.shutdown().await;
                return Err(format!(
                    "ACP session/new failed for `{}`: {err}",
                    sig.command
                ));
            }
        };

        let supports_images = init.agent_capabilities.prompt_capabilities.image;
        let supports_embedded_context = init.agent_capabilities.prompt_capabilities.embedded_context;
        let client = Arc::new(client);
        let session_id = sess.session_id;

        let mut map = self.sessions.lock().await;
        map.insert(
            key,
            ActiveAcpSession {
                client: client.clone(),
                session_id: session_id.clone(),
                sig,
                supports_images,
                supports_embedded_context,
                last_model: None,
            },
        );
        Ok((
            client,
            session_id,
            supports_images,
            supports_embedded_context,
            None,
        ))
    }
}

impl WhaleDaemon {
    /// Returns a live resolver of configured external ACP agents (from `runtime.json`)
    /// so Dive's native `acp_delegate` tool can invoke any configured or preset ACP harness.
    pub fn configured_acp_agent_resolver(&self) -> AcpAgentResolver {
        let snapshot_list = {
            let st = read_lock(&self.runtime_state);
            st.providers
                .iter()
                .filter(|p| p.protocol.is_acp())
                .filter_map(|p| {
                    let cmd = p
                        .acp_command
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    Some(ConfiguredAcpAgent {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        command: cmd.to_string(),
                        args: p.acp_args.clone(),
                        env: p.acp_env.clone(),
                        default_model: p.models.first().cloned(),
                    })
                })
                .collect::<Vec<_>>()
        };
        Arc::new(move || snapshot_list.clone())
    }

    /// Build a Layer-2 [`CoreAcpBackend`] backed by this `WhaleDaemon`'s SQLite store,
    /// configured HTTP model providers, worktree sandbox, and project rules loader.
    ///
    /// Used by `dive acp` to allow external harnesses (Zed, T3 Code, OpenCode, Claude, Codex,
    /// another Dive instance, etc.) to call Dive's model-facing core over ACP v1.
    pub fn build_core_acp_backend(
        &self,
        model_override: Option<String>,
        effort_override: Option<ReasoningEffort>,
        sandbox_override: Option<SandboxMode>,
    ) -> Arc<CoreAcpBackend> {
        let (
            default_provider,
            default_model,
            available_models,
            effort,
            sandbox_mode,
            ctx_window,
            max_out,
            http_providers,
        ) = {
            let st = read_lock(&self.runtime_state);
            let http_list: Vec<StoredProvider> = st
                .providers
                .iter()
                .filter(|p| !p.protocol.is_acp())
                .cloned()
                .collect();

            let active_http = http_list
                .iter()
                .find(|p| p.id == st.active_provider_id)
                .or_else(|| http_list.first())
                .cloned();

            let cfg = st.active_deepseek_config();
            let chosen_model = model_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| cfg.default_model.clone());

            let mut all_models = Vec::new();
            all_models.push(chosen_model.clone());
            for p in &http_list {
                for m in &p.models {
                    if !all_models.contains(m) {
                        all_models.push(m.clone());
                    }
                }
            }

            let ctx_w = active_http
                .as_ref()
                .map(|p| p.resolve_context_window(&chosen_model));
            let max_o = active_http.as_ref().and_then(|p| p.max_output_tokens);

            (
                Arc::new(DeepSeekProvider::new(cfg)) as Arc<dyn ModelProvider>,
                chosen_model,
                all_models,
                effort_override.unwrap_or(st.reasoning_effort),
                sandbox_override.unwrap_or(st.sandbox_mode),
                ctx_w,
                max_o,
                http_list,
            )
        };

        let model_resolver: ModelResolver = Arc::new(move |requested_model: &str| {
            let found = http_providers
                .iter()
                .find(|p| p.models.iter().any(|m| m == requested_model))?;
            let cfg = DeepSeekConfig::with_protocol(
                found.protocol,
                found.base_url.clone(),
                found.api_key.clone(),
                requested_model.to_string(),
            )
            .with_default_max_tokens(found.max_output_tokens);
            let provider: Arc<dyn ModelProvider> = Arc::new(DeepSeekProvider::new(cfg));
            let cw = Some(found.resolve_context_window(requested_model));
            Some((provider, cw, found.max_output_tokens))
        });

        let mut acp_cfg = CoreAcpConfig::new(self.whale_id(), default_model);
        acp_cfg.available_models = available_models;
        acp_cfg.default_reasoning_effort = effort;
        acp_cfg.default_sandbox_mode = sandbox_mode;
        acp_cfg.context_window = ctx_window;
        acp_cfg.max_output_tokens = max_out;
        acp_cfg.model_resolver = Some(model_resolver);
        acp_cfg.system_prompt_builder = Arc::new(|cwd| {
            let rules = crate::local_ipc::load_project_rules(cwd);
            crate::build_agent_system_prompt(Some(cwd), rules.as_deref())
        });

        Arc::new(CoreAcpBackend::new(
            default_provider,
            Arc::new(LocalProcessSandbox),
            self.store.clone(),
            self.jobs.clone(),
            acp_cfg,
        ))
    }
}

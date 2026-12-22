//! Layer-3 ACP runtime integration for `dive-server`.
//!
//! Provides:
//! 1. [`AcpSessionManager`]: manages persistent external ACP harness sessions (e.g. `agy`, `pi`,
//!    `opencode`, `codex`, `claude`, `gemini`, `dive-acp`, or arbitrary custom commands) per Dive
//!    thread, translating live ACP `session/update` notifications into Dive `TurnStreamChunk`s,
//!    persisting them as durable SQLite `ThreadEvent`s, and executing T3 Code-grade Context
//!    Handoffs on in-session provider switches, A→B→A delta returns, budget exhaustion, daemon
//!    restart resume failures, uncertain deliveries, and start-time session loss.
//! 2. [`WhaleDaemon::build_core_acp_backend`]: exposes `WhaleDaemon`'s model-facing core harness
//!    (with all configured HTTP providers/models, persistent threads, worktrees, tools, and
//!    subagents) as a standard ACP v1 Agent server (`dive acp`).
//! 3. [`WhaleDaemon::configured_acp_agent_resolver`]: supplies configured ACP agents from
//!    `runtime.json` to `dive-harness`'s `acp_delegate` tool.

use crate::{StoredProvider, WhaleDaemon, read_lock};
use chrono::Utc;
use dive_acp::schema as acp;
use dive_acp::{AcpAgentSpec, AcpClient, AcpError, AcpTurnTranslator, dive_prompt_to_acp_blocks};
use dive_harness::{
    AcpAgentResolver, CancelSignal, ConfiguredAcpAgent, CoreAcpBackend, CoreAcpConfig,
    HandoffBudgetInput, ModelResolver, PreparedHandoffPacket, SandboxAcpClientHandler,
    estimate_handoff_tokens, events_since_context_boundary, extract_historical_items,
    handoff_budget, handoff_token_cap_from_env, is_slash_command_message, prepare_handoff_packet,
    with_inline_context,
};
use dive_llm::{DeepSeekConfig, DeepSeekProvider, ModelProvider};
use dive_proto::{
    ContextHandoffDeliveryStatus, ContextHandoffNotice, ContextHandoffStrategy, FileAttachment,
    ImageAttachment, LocalIpcResponse, ProviderProtocol, ProviderSessionBinding, ReasoningEffort,
    SandboxMode, ThreadEvent, ThreadId, TurnId, TurnStreamChunk, WhaleId,
};
use dive_sandbox::{LocalProcessSandbox, SandboxPolicy};
use dive_store::EventStore;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use uuid::Uuid;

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

type ReusableAcpSession = (Arc<AcpClient>, acp::SessionId, bool, bool, Option<String>);

type PromptAttemptOk = (
    String,
    Option<String>,
    Option<dive_proto::TokenUsage>,
    Vec<ThreadEvent>,
    bool,
);

struct PromptAttemptErr {
    err: AcpError,
    partial_answer: String,
    pending_events: Vec<ThreadEvent>,
}

struct ResolvedAcpSession {
    client: Arc<AcpClient>,
    session_id: acp::SessionId,
    supports_images: bool,
    supports_embedded_context: bool,
    prev_model: Option<String>,
    handoff_packet: Option<PreparedHandoffPacket>,
    handoff_reason: Option<String>,
    from_provider: Option<String>,
    from_model: Option<String>,
    recovered_already: bool,
}

/// Manages live external ACP subprocess sessions keyed by `(ThreadId, provider_id)`, backed by
/// durable SQLite `ProviderSessionBinding` records for native resume and T3-grade context handoff.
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

    async fn evict_key(&self, key: &SessionKey) {
        let removed = {
            let mut map = self.sessions.lock().await;
            map.remove(key)
        };
        if let Some(sess) = removed
            && let Ok(c) = Arc::try_unwrap(sess.client)
        {
            c.shutdown().await;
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

        // Snapshot prior events & persisted provider bindings BEFORE appending the new user turn.
        let (prior_events, existing_binding, all_bindings, thread_summary) = {
            let store_clone = store.clone();
            let pid = provider.id.clone();
            tokio::task::spawn_blocking(move || {
                let evs = store_clone.load_events_with_seq(thread_id)?;
                let binding = store_clone.get_provider_binding(thread_id, &pid)?;
                let all = store_clone.list_provider_bindings(thread_id)?;
                let summary = store_clone.get_thread(thread_id)?;
                Ok::<_, dive_store::StoreError>((evs, binding, all, summary))
            })
            .await
            .map_err(|e| format!("store worker failed: {e}"))?
            .map_err(|e| e.to_string())?
        };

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
        let user_seq = {
            let store_clone = store.clone();
            tokio::task::spawn_blocking(move || store_clone.append_event(thread_id, &user_ev))
                .await
                .map_err(|e| format!("store worker failed: {e}"))?
                .map_err(|e| e.to_string())?
        };

        let sig = SessionSignature {
            command: cmd,
            args: provider.acp_args.clone(),
            env: provider.acp_env.clone(),
            cwd: cwd.clone(),
            sandbox_mode,
        };
        let key = (thread_id, provider.id.clone());
        let model_window = provider.resolve_context_window(requested_model);

        let mut resolved = self
            .resolve_session_and_handoff(
                key.clone(),
                sig.clone(),
                thread_id,
                provider,
                requested_model,
                model_window,
                &prompt,
                images.len(),
                files.len(),
                &prior_events,
                existing_binding.as_ref(),
                &all_bindings,
                thread_summary.as_ref(),
            )
            .await?;

        self.apply_model_option(
            &key,
            &resolved.client,
            &resolved.session_id,
            requested_model,
            resolved.prev_model.as_deref(),
        )
        .await;

        let defer_inline = is_slash_command_message(&prompt);

        // Two-phase handoff delivery tracking (matching T3 Code `deliverContextHandoffs`):
        // persist `Pending` binding & emit `ThreadEvent::ContextHandoff` BEFORE dispatching prompt.
        let mut delivered_item_ids: Vec<String> = existing_binding
            .as_ref()
            .filter(|b| b.native_session_id.as_deref() == Some(resolved.session_id.0.as_ref()))
            .map(|b| b.delivered_item_ids.clone())
            .unwrap_or_default();
        let mut omitted_item_ids: Vec<String> = Vec::new();
        let mut had_inline_handoff = false;

        let mut effective_prompt = prompt.clone();
        if let Some(ref pkt) = resolved.handoff_packet
            && !defer_inline
        {
            had_inline_handoff = true;
            effective_prompt = with_inline_context(&pkt.rendered_context, &prompt);
            Self::emit_handoff_record(
                &store,
                &tx,
                thread_id,
                turn_id,
                pkt,
                resolved.from_provider.clone(),
                resolved.from_model.clone(),
                provider.id.clone(),
                Some(requested_model.to_string()),
                resolved.handoff_reason.clone(),
                ContextHandoffDeliveryStatus::Pending,
            )
            .await;
            merge_unique_ids(&mut delivered_item_ids, &pkt.selected_item_ids);
            omitted_item_ids = pkt.omitted_item_ids.clone();

            let pending_binding = ProviderSessionBinding {
                thread_id,
                provider_id: provider.id.clone(),
                provider_protocol: ProviderProtocol::Acp,
                native_session_id: Some(resolved.session_id.0.to_string()),
                last_model: Some(requested_model.to_string()),
                last_event_seq: pkt.max_event_seq,
                last_turn_ordinal: pkt.covered_to_turn,
                delivery_status: ContextHandoffDeliveryStatus::Pending,
                delivered_item_ids: delivered_item_ids.clone(),
                omitted_item_ids: omitted_item_ids.clone(),
                errored: false,
                updated_at: Utc::now(),
            };
            Self::save_binding(&store, pending_binding).await;
        }

        let _ = tx.send(LocalIpcResponse::StreamChunk {
            thread_id,
            chunk: TurnStreamChunk::StepStarted { step: 1 },
        });

        let mut attempt_res = self
            .execute_prompt_attempt(
                &resolved.client,
                &resolved.session_id,
                thread_id,
                turn_id,
                &effective_prompt,
                &images,
                &files,
                resolved.supports_images,
                resolved.supports_embedded_context,
                &tx,
                cancel.as_ref(),
            )
            .await;

        // T3 Code `recoverLostNativeSession`: if the native session fails before emitting output
        // due to session loss, transport closure, or process crash, automatically open a fresh
        // native session, prepare a full-thread `RecoveryFallback` handoff, and retry ONCE!
        if let Err(ref attempt_err) = attempt_res {
            let was_cancelled = cancel.as_ref().is_some_and(CancelSignal::is_cancelled);
            if !was_cancelled
                && !resolved.recovered_already
                && attempt_err.partial_answer.trim().is_empty()
                && attempt_err.pending_events.is_empty()
                && is_native_session_lost_error(&attempt_err.err)
            {
                warn!(
                    err = %attempt_err.err,
                    provider = %provider.id,
                    thread_id = %thread_id.0,
                    "ACP native session lost on turn start; recovering in a fresh session with full context handoff"
                );
                self.evict_key(&key).await;
                let failed_sid = resolved.session_id.0.to_string();
                match self.spawn_fresh_session(key.clone(), sig.clone(), Some(&failed_sid)).await {
                    Ok((new_client, new_sid, sup_img, sup_ctx)) => {
                        self.apply_model_option(&key, &new_client, &new_sid, requested_model, None)
                            .await;
                        let budget = handoff_budget(&HandoffBudgetInput {
                            token_cap: handoff_token_cap_from_env(),
                            model_context_window: Some(model_window),
                            provider_max_tokens: None,
                            used_tokens: None,
                            native_context_estimate: 0,
                            user_text: &prompt,
                            image_count: images.len(),
                            file_count: files.len(),
                        });
                        let recovery_pkt = prepare_handoff_packet(
                            thread_id,
                            &prior_events,
                            ContextHandoffStrategy::RecoveryFallback,
                            0,
                            &HashSet::new(),
                            0,
                            &[],
                            budget,
                            Some("Recovered into a fresh native session after the previous session became unavailable."),
                        )
                        .ok()
                        .flatten();

                        let retry_prompt = if let Some(ref rpkt) = recovery_pkt
                            && !defer_inline
                        {
                            had_inline_handoff = true;
                            delivered_item_ids = rpkt.selected_item_ids.clone();
                            omitted_item_ids = rpkt.omitted_item_ids.clone();
                            Self::emit_handoff_record(
                                &store,
                                &tx,
                                thread_id,
                                turn_id,
                                rpkt,
                                Some(provider.id.clone()),
                                existing_binding.as_ref().and_then(|b| b.last_model.clone()),
                                provider.id.clone(),
                                Some(requested_model.to_string()),
                                Some("native_session_lost_on_start".into()),
                                ContextHandoffDeliveryStatus::Pending,
                            )
                            .await;
                            let pending_binding = ProviderSessionBinding {
                                thread_id,
                                provider_id: provider.id.clone(),
                                provider_protocol: ProviderProtocol::Acp,
                                native_session_id: Some(new_sid.0.to_string()),
                                last_model: Some(requested_model.to_string()),
                                last_event_seq: rpkt.max_event_seq,
                                last_turn_ordinal: rpkt.covered_to_turn,
                                delivery_status: ContextHandoffDeliveryStatus::Pending,
                                delivered_item_ids: delivered_item_ids.clone(),
                                omitted_item_ids: omitted_item_ids.clone(),
                                errored: false,
                                updated_at: Utc::now(),
                            };
                            Self::save_binding(&store, pending_binding).await;
                            with_inline_context(&rpkt.rendered_context, &prompt)
                        } else {
                            delivered_item_ids.clear();
                            omitted_item_ids.clear();
                            prompt.clone()
                        };

                        resolved.client = new_client;
                        resolved.session_id = new_sid;
                        resolved.supports_images = sup_img;
                        resolved.supports_embedded_context = sup_ctx;
                        resolved.recovered_already = true;

                        attempt_res = self
                            .execute_prompt_attempt(
                                &resolved.client,
                                &resolved.session_id,
                                thread_id,
                                turn_id,
                                &retry_prompt,
                                &images,
                                &files,
                                resolved.supports_images,
                                resolved.supports_embedded_context,
                                &tx,
                                cancel.as_ref(),
                            )
                            .await;
                    }
                    Err(spawn_err) => {
                        warn!(%spawn_err, "failed to open fresh ACP session during recovery");
                    }
                }
            }
        }

        match attempt_res {
            Ok((answer, reasoning_summary, usage, pending_events, was_cancelled)) => {
                let mut last_seq = user_seq;
                if !pending_events.is_empty() {
                    let store_clone = store.clone();
                    let evs_to_write = pending_events;
                    if let Ok(Ok(seq)) = tokio::task::spawn_blocking(move || {
                        let mut max_s = 0i64;
                        for ev in &evs_to_write {
                            max_s = max_s.max(store_clone.append_event(thread_id, ev)?);
                        }
                        Ok::<_, dive_store::StoreError>(max_s)
                    })
                    .await
                    {
                        last_seq = last_seq.max(seq);
                    }
                }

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
                    if let Ok(Ok(seq)) = tokio::task::spawn_blocking(move || {
                        store_clone.append_event(thread_id, &assistant_ev)
                    })
                    .await
                    {
                        last_seq = last_seq.max(seq);
                    }
                }

                // Update durable binding with delivered status & latest event seq so future
                // daemon restarts can resume natively and A→B→A switches send only the delta!
                let next_turn_ord = prior_events
                    .iter()
                    .filter(|(_, e)| matches!(e, ThreadEvent::UserMessage { .. }))
                    .count() as u64
                    + 1;
                let final_binding = ProviderSessionBinding {
                    thread_id,
                    provider_id: provider.id.clone(),
                    provider_protocol: ProviderProtocol::Acp,
                    native_session_id: Some(resolved.session_id.0.to_string()),
                    last_model: Some(requested_model.to_string()),
                    last_event_seq: last_seq,
                    last_turn_ordinal: next_turn_ord,
                    delivery_status: if had_inline_handoff {
                        ContextHandoffDeliveryStatus::Inline
                    } else {
                        ContextHandoffDeliveryStatus::Native
                    },
                    delivered_item_ids,
                    omitted_item_ids,
                    errored: false,
                    updated_at: Utc::now(),
                };
                Self::save_binding(&store, final_binding).await;

                if was_cancelled {
                    Err("turn cancelled".to_string())
                } else {
                    Ok(answer)
                }
            }
            Err(attempt_err) => {
                let PromptAttemptErr {
                    err,
                    pending_events,
                    ..
                } = *attempt_err;
                if !pending_events.is_empty() {
                    let store_clone = store.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        for ev in &pending_events {
                            let _ = store_clone.append_event(thread_id, ev);
                        }
                    })
                    .await;
                }
                warn!(%err, provider = %provider.id, "ACP session turn failed; marking binding errored & evicting session");
                self.evict_key(&key).await;

                // Mark binding errored so the next turn automatically performs fresh recovery handoff.
                let errored_binding = ProviderSessionBinding {
                    thread_id,
                    provider_id: provider.id.clone(),
                    provider_protocol: ProviderProtocol::Acp,
                    native_session_id: Some(resolved.session_id.0.to_string()),
                    last_model: Some(requested_model.to_string()),
                    last_event_seq: existing_binding
                        .as_ref()
                        .map(|b| b.last_event_seq)
                        .unwrap_or(0),
                    last_turn_ordinal: existing_binding
                        .as_ref()
                        .map(|b| b.last_turn_ordinal)
                        .unwrap_or(0),
                    delivery_status: ContextHandoffDeliveryStatus::Failed,
                    delivered_item_ids,
                    omitted_item_ids,
                    errored: true,
                    updated_at: Utc::now(),
                };
                Self::save_binding(&store, errored_binding).await;

                let was_cancelled = cancel.as_ref().is_some_and(CancelSignal::is_cancelled);
                if was_cancelled {
                    Err("turn cancelled".to_string())
                } else {
                    Err(format!("ACP agent `{}` error: {err}", provider.name))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_prompt_attempt(
        &self,
        client: &Arc<AcpClient>,
        session_id: &acp::SessionId,
        thread_id: ThreadId,
        turn_id: TurnId,
        effective_prompt: &str,
        images: &[ImageAttachment],
        files: &[FileAttachment],
        supports_images: bool,
        supports_embedded_context: bool,
        tx: &tokio::sync::mpsc::UnboundedSender<LocalIpcResponse>,
        cancel: Option<&CancelSignal>,
    ) -> Result<PromptAttemptOk, Box<PromptAttemptErr>> {
        let blocks = dive_prompt_to_acp_blocks(
            effective_prompt,
            images,
            files,
            supports_images,
            supports_embedded_context,
        );

        let cancel_task = cancel.map(|sig| {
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
            .prompt_streaming(session_id, blocks, |upd| {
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

        let was_cancelled = cancel.is_some_and(CancelSignal::is_cancelled)
            || matches!(
                prompt_res,
                Ok(ref out) if out.stop_reason == acp::StopReason::Cancelled
            );

        let (closing_chunks, closing_events) = translator.finalize_open_tools(was_cancelled);
        for chunk in closing_chunks {
            let _ = tx.send(LocalIpcResponse::StreamChunk { thread_id, chunk });
        }
        pending_events.extend(closing_events);

        match prompt_res {
            Ok(_) => Ok((
                translator.answer().to_string(),
                translator.reasoning(),
                translator.usage(),
                pending_events,
                was_cancelled,
            )),
            Err(err) => Err(Box::new(PromptAttemptErr {
                err,
                partial_answer: translator.answer().to_string(),
                pending_events,
            })),
        }
    }

    async fn apply_model_option(
        &self,
        key: &SessionKey,
        client: &Arc<AcpClient>,
        session_id: &acp::SessionId,
        requested_model: &str,
        prev_model: Option<&str>,
    ) {
        let normalized_model = requested_model.trim();
        if !normalized_model.is_empty()
            && !normalized_model.eq_ignore_ascii_case("default")
            && prev_model != Some(normalized_model)
        {
            if let Err(err) = client
                .set_config_option(session_id.clone(), "model", normalized_model)
                .await
            {
                debug!(%err, model = normalized_model, "ACP agent ignored model config option");
            } else {
                let mut map = self.sessions.lock().await;
                if let Some(entry) = map.get_mut(key) {
                    entry.last_model = Some(normalized_model.to_string());
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_session_and_handoff(
        &self,
        key: SessionKey,
        sig: SessionSignature,
        thread_id: ThreadId,
        provider: &StoredProvider,
        _requested_model: &str,
        model_window: usize,
        prompt: &str,
        image_count: usize,
        file_count: usize,
        prior_events: &[(i64, ThreadEvent)],
        existing_binding: Option<&ProviderSessionBinding>,
        all_bindings: &[ProviderSessionBinding],
        thread_summary: Option<&dive_proto::ThreadSummary>,
    ) -> Result<ResolvedAcpSession, String> {
        let (boundary_seq, bounded_events) = events_since_context_boundary(prior_events);
        let has_prior_history = bounded_events.iter().any(|(_, e)| {
            matches!(
                e,
                ThreadEvent::UserMessage { .. }
                    | ThreadEvent::AssistantMessage { .. }
                    | ThreadEvent::Compacted { .. }
                    | ThreadEvent::ContextHandoff {
                        strategy: ContextHandoffStrategy::ForkDelta
                            | ContextHandoffStrategy::ImportedContext
                            | ContextHandoffStrategy::WorktreeHandoff,
                        ..
                    }
            )
        });

        let latest_other_binding = all_bindings
            .iter()
            .find(|b| b.provider_id != provider.id && b.last_event_seq > boundary_seq);
        let from_provider = latest_other_binding
            .map(|b| b.provider_id.clone())
            .or_else(|| {
                existing_binding
                    .filter(|b| b.last_event_seq > boundary_seq)
                    .map(|b| b.provider_id.clone())
            });
        let from_model = latest_other_binding
            .and_then(|b| b.last_model.clone())
            .or_else(|| existing_binding.and_then(|b| b.last_model.clone()));

        let binding_predates_boundary = existing_binding
            .is_some_and(|b| boundary_seq > 0 && b.last_event_seq <= boundary_seq);
        let binding_uncertain = existing_binding
            .is_some_and(|b| b.delivery_status == ContextHandoffDeliveryStatus::Pending);
        let binding_errored = existing_binding.is_some_and(|b| b.errored);

        // Check in-memory live session first.
        let mut live_reusable: Option<ReusableAcpSession> = None;
        let mut sig_cwd_changed = false;
        let stale = {
            let mut map = self.sessions.lock().await;
            if let Some(existing) = map.get(&key) {
                let alive_and_matching = existing.sig == sig
                    && existing.client.is_alive()
                    && !binding_predates_boundary
                    && !binding_uncertain
                    && !binding_errored;
                if alive_and_matching {
                    live_reusable = Some((
                        existing.client.clone(),
                        existing.session_id.clone(),
                        existing.supports_images,
                        existing.supports_embedded_context,
                        existing.last_model.clone(),
                    ));
                    None
                } else {
                    sig_cwd_changed = existing.sig.cwd != sig.cwd;
                    map.remove(&key)
                }
            } else {
                None
            }
        };
        if let Some(old) = stale
            && let Ok(c) = Arc::try_unwrap(old.client)
        {
            c.shutdown().await;
        }

        // If no live in-memory session, try native resume/load when we have a clean persisted binding.
        let mut resumed_from_disk = false;
        let mut recovery_reason: Option<String> = None;
        let mut avoid_session_id: Option<String> = None;

        if live_reusable.is_none()
            && let Some(binding) = existing_binding
            && !binding_predates_boundary
            && !sig_cwd_changed
            && let Some(ref persisted_sid) = binding.native_session_id
        {
            if binding_uncertain {
                recovery_reason = Some("uncertain_history_delivery".into());
                avoid_session_id = Some(persisted_sid.clone());
            } else if binding_errored {
                recovery_reason = Some("previous_session_errored".into());
                avoid_session_id = Some(persisted_sid.clone());
            } else {
                match self
                    .try_resume_persisted_session(key.clone(), sig.clone(), persisted_sid)
                    .await
                {
                    Ok(resumed) => {
                        info!(
                            provider = %provider.id,
                            thread_id = %thread_id.0,
                            session_id = %persisted_sid,
                            "resumed persisted ACP native session"
                        );
                        live_reusable = Some(resumed);
                        resumed_from_disk = true;
                    }
                    Err(reason) => {
                        warn!(
                            provider = %provider.id,
                            thread_id = %thread_id.0,
                            session_id = %persisted_sid,
                            %reason,
                            "could not resume persisted ACP session; falling back to fresh session recovery handoff"
                        );
                        recovery_reason = Some("resume_failed".into());
                        avoid_session_id = Some(persisted_sid.clone());
                    }
                }
            }
        }

        let token_cap = handoff_token_cap_from_env();

        // Case 1: Live (or freshly resumed) native session exists → compute DeltaSinceLastSeen if
        // any turns ran on other providers or failed/missed since `last_event_seq`!
        if let Some((client, session_id, sup_img, sup_ctx, prev_model)) = live_reusable {
            let last_seen_seq = existing_binding
                .map(|b| b.last_event_seq)
                .unwrap_or(0)
                .max(boundary_seq);
            let already_delivered: HashSet<String> = existing_binding
                .map(|b| b.delivered_item_ids.iter().cloned().collect())
                .unwrap_or_default();
            let prior_omitted_ids: Vec<String> = existing_binding
                .map(|b| b.omitted_item_ids.clone())
                .unwrap_or_default();

            let has_unseen_events = bounded_events.iter().any(|(s, _)| *s > last_seen_seq);
            if !has_unseen_events {
                return Ok(ResolvedAcpSession {
                    client,
                    session_id,
                    supports_images: sup_img,
                    supports_embedded_context: sup_ctx,
                    prev_model,
                    handoff_packet: None,
                    handoff_reason: None,
                    from_provider: None,
                    from_model: None,
                    recovered_already: false,
                });
            }

            // Estimate native context already occupying this session so we respect remaining budget.
            let native_estimate = estimate_native_session_tokens(prior_events, last_seen_seq);
            let delta_budget = handoff_budget(&HandoffBudgetInput {
                token_cap,
                model_context_window: Some(model_window),
                provider_max_tokens: None,
                used_tokens: None,
                native_context_estimate: native_estimate,
                user_text: prompt,
                image_count,
                file_count,
            });

            match prepare_handoff_packet(
                thread_id,
                prior_events,
                ContextHandoffStrategy::DeltaSinceLastSeen,
                last_seen_seq,
                &already_delivered,
                prior_omitted_ids.len(),
                &prior_omitted_ids,
                delta_budget,
                None,
            ) {
                Ok(pkt) => {
                    let reason = if latest_other_binding.is_some() {
                        Some("provider_switch_delta".into())
                    } else if resumed_from_disk {
                        Some("resumed_session_delta".into())
                    } else {
                        Some("retry_missed_turns".into())
                    };
                    return Ok(ResolvedAcpSession {
                        client,
                        session_id,
                        supports_images: sup_img,
                        supports_embedded_context: sup_ctx,
                        prev_model,
                        handoff_packet: pkt,
                        handoff_reason: reason,
                        from_provider,
                        from_model,
                        recovered_already: false,
                    });
                }
                Err(exhausted) => {
                    // T3 Code `handoff_budget_exhausted`: native session doesn't have room for
                    // the delta, so abandon it and recover cleanly in a fresh native session!
                    warn!(
                        provider = %provider.id,
                        thread_id = %thread_id.0,
                        %exhausted,
                        "delta handoff exceeded remaining native context budget; opening fresh session with full recovery handoff"
                    );
                    avoid_session_id = Some(session_id.0.to_string());
                    self.evict_key(&key).await;
                    recovery_reason = Some("handoff_budget_exhausted".into());
                }
            }
        }

        // Case 2: Open a fresh native ACP session and prepare FullThread / RecoveryFallback /
        // ForkContext / WorktreeHandoff packet if prior history exists since the last boundary.
        let (client, session_id, sup_img, sup_ctx) = self
            .spawn_fresh_session(key, sig, avoid_session_id.as_deref())
            .await?;

        if !has_prior_history {
            return Ok(ResolvedAcpSession {
                client,
                session_id,
                supports_images: sup_img,
                supports_embedded_context: sup_ctx,
                prev_model: None,
                handoff_packet: None,
                handoff_reason: None,
                from_provider: None,
                from_model: None,
                recovered_already: recovery_reason.is_some(),
            });
        }

        let (strategy, reason, extra_note) = if let Some(ref r) = recovery_reason {
            (
                ContextHandoffStrategy::RecoveryFallback,
                Some(r.clone()),
                Some("Recovered conversation context in a fresh native session."),
            )
        } else if sig_cwd_changed {
            (
                ContextHandoffStrategy::WorktreeHandoff,
                Some("workspace_changed".into()),
                Some("Thread workspace directory changed; continuing in a fresh native session."),
            )
        } else if latest_other_binding.is_some() {
            (
                ContextHandoffStrategy::FullThread,
                Some("provider_switch".into()),
                None,
            )
        } else if thread_summary.is_some_and(|s| s.parent_thread_id.is_some()) {
            (
                ContextHandoffStrategy::ForkContext,
                Some("fork_context".into()),
                Some("Forked conversation history handed off into a fresh native session."),
            )
        } else {
            (
                ContextHandoffStrategy::FullThread,
                Some("initial_history_handoff".into()),
                None,
            )
        };

        let fresh_budget = handoff_budget(&HandoffBudgetInput {
            token_cap,
            model_context_window: Some(model_window),
            provider_max_tokens: None,
            used_tokens: None,
            native_context_estimate: 0,
            user_text: prompt,
            image_count,
            file_count,
        });

        let pkt = prepare_handoff_packet(
            thread_id,
            prior_events,
            strategy,
            0,
            &HashSet::new(),
            0,
            &[],
            fresh_budget,
            extra_note,
        )
        .ok()
        .flatten();

        Ok(ResolvedAcpSession {
            client,
            session_id,
            supports_images: sup_img,
            supports_embedded_context: sup_ctx,
            prev_model: None,
            handoff_packet: pkt,
            handoff_reason: reason,
            from_provider,
            from_model,
            recovered_already: recovery_reason.is_some(),
        })
    }

    async fn try_resume_persisted_session(
        &self,
        key: SessionKey,
        sig: SessionSignature,
        persisted_sid: &str,
    ) -> Result<ReusableAcpSession, String> {
        let client = Self::spawn_and_init_client(&sig).await?;
        let init = client
            .init_info()
            .await
            .ok_or_else(|| "missing initialize response".to_string())?;
        let supports_images = init.agent_capabilities.prompt_capabilities.image;
        let supports_embedded_context = init.agent_capabilities.prompt_capabilities.embedded_context;
        let can_resume = init.agent_capabilities.session_capabilities.resume.is_some();
        let can_load = init.agent_capabilities.load_session;

        let sid = acp::SessionId::new(persisted_sid.to_string());
        let resume_result = if can_resume {
            client
                .resume_session(sid.clone(), sig.cwd.clone())
                .await
                .map(|_| ())
                .map_err(|e| format!("session/resume failed: {e}"))
        } else if can_load {
            client
                .load_session(sid.clone(), sig.cwd.clone())
                .await
                .map(|_| ())
                .map_err(|e| format!("session/load failed: {e}"))
        } else {
            Err("ACP agent does not advertise session/resume or session/load".into())
        };

        if let Err(err) = resume_result {
            client.shutdown().await;
            return Err(err);
        }

        let client = Arc::new(client);
        let mut map = self.sessions.lock().await;
        map.insert(
            key,
            ActiveAcpSession {
                client: client.clone(),
                session_id: sid.clone(),
                sig,
                supports_images,
                supports_embedded_context,
                last_model: None,
            },
        );
        Ok((client, sid, supports_images, supports_embedded_context, None))
    }

    async fn spawn_fresh_session(
        &self,
        key: SessionKey,
        sig: SessionSignature,
        avoid_session_id: Option<&str>,
    ) -> Result<(Arc<AcpClient>, acp::SessionId, bool, bool), String> {
        let client = Self::spawn_and_init_client(&sig).await?;
        let init = client
            .init_info()
            .await
            .ok_or_else(|| "missing initialize response".to_string())?;
        let supports_images = init.agent_capabilities.prompt_capabilities.image;
        let supports_embedded_context = init.agent_capabilities.prompt_capabilities.embedded_context;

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

        // Guard matching T3 Code: verify the provider didn't hand back the broken session ID.
        if let Some(broken_id) = avoid_session_id
            && sess.session_id.0.as_ref() == broken_id
        {
            client.shutdown().await;
            return Err(format!(
                "ACP agent `{}` returned its previous broken session `{broken_id}` when asked for a fresh session",
                sig.command
            ));
        }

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
        Ok((client, session_id, supports_images, supports_embedded_context))
    }

    async fn spawn_and_init_client(sig: &SessionSignature) -> Result<AcpClient, String> {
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

        if let Err(err) = client.initialize().await {
            client.shutdown().await;
            return Err(format!("ACP initialize failed for `{}`: {err}", sig.command));
        }
        Ok(client)
    }

    #[allow(clippy::too_many_arguments)]
    async fn emit_handoff_record(
        store: &Arc<dyn EventStore>,
        tx: &tokio::sync::mpsc::UnboundedSender<LocalIpcResponse>,
        thread_id: ThreadId,
        turn_id: TurnId,
        pkt: &PreparedHandoffPacket,
        from_provider: Option<String>,
        from_model: Option<String>,
        to_provider: String,
        to_model: Option<String>,
        reason: Option<String>,
        delivery_status: ContextHandoffDeliveryStatus,
    ) {
        let handoff_id = Uuid::new_v4();
        let notice = ContextHandoffNotice {
            handoff_id,
            strategy: pkt.strategy,
            from_provider: from_provider.clone(),
            from_model: from_model.clone(),
            to_provider: to_provider.clone(),
            to_model: to_model.clone(),
            reason: reason.clone(),
            selected_items: pkt.selected_items,
            omitted_items: pkt.omitted_items,
            covered_from_turn: pkt.covered_from_turn,
            covered_to_turn: pkt.covered_to_turn,
            summary: pkt.coverage.clone(),
        };
        let _ = tx.send(LocalIpcResponse::StreamChunk {
            thread_id,
            chunk: TurnStreamChunk::ContextHandoff(notice),
        });
        let ev = ThreadEvent::ContextHandoff {
            thread_id,
            turn_id,
            handoff_id,
            strategy: pkt.strategy,
            from_provider,
            from_model,
            to_provider,
            to_model,
            source_thread_id: Some(thread_id),
            reason,
            selected_items: pkt.selected_items,
            omitted_items: pkt.omitted_items,
            omitted_item_ids: pkt.omitted_item_ids.clone(),
            covered_from_turn: pkt.covered_from_turn,
            covered_to_turn: pkt.covered_to_turn,
            delivery_status,
            summary: pkt.rendered_context.clone(),
            timestamp: Utc::now(),
        };
        let store_clone = store.clone();
        let _ = tokio::task::spawn_blocking(move || store_clone.append_event(thread_id, &ev)).await;
    }

    async fn save_binding(store: &Arc<dyn EventStore>, binding: ProviderSessionBinding) {
        let store_clone = store.clone();
        let _ =
            tokio::task::spawn_blocking(move || store_clone.upsert_provider_binding(&binding)).await;
    }
}

/// Estimates how many tokens of history are already resident in a native ACP session (up to
/// `up_to_seq`), mirroring T3 Code's `nativeContextEstimate`.
fn estimate_native_session_tokens(events: &[(i64, ThreadEvent)], up_to_seq: i64) -> usize {
    let (items, _, _) = extract_historical_items(events, 0, &HashSet::new(), false);
    items
        .into_iter()
        .filter(|i| i.seq <= up_to_seq)
        .map(|i| estimate_handoff_tokens(&i.text))
        .sum()
}

/// Detects whether an `AcpError` indicates a dead, missing, or corrupted native session eligible
/// for automatic fresh-session recovery handoff (mirroring T3 Code's `nativeSessionLoadFailed`).
fn is_native_session_lost_error(err: &AcpError) -> bool {
    match err {
        AcpError::Closed(_) | AcpError::Io(_) | AcpError::Timeout(_) => true,
        AcpError::Rpc { message, .. } => {
            let lower = message.to_ascii_lowercase();
            lower.contains("session not found")
                || lower.contains("unknown session")
                || lower.contains("session expired")
                || lower.contains("invalid_encrypted_content")
                || lower.contains("no such session")
                || lower.contains("session closed")
        }
        AcpError::Protocol(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("closed") || lower.contains("eof") || lower.contains("session")
        }
        _ => false,
    }
}

fn merge_unique_ids(dst: &mut Vec<String>, src: &[String]) {
    let mut seen: HashSet<String> = dst.iter().cloned().collect();
    for id in src {
        if seen.insert(id.clone()) {
            dst.push(id.clone());
        }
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
                found.protocol_for_model(requested_model),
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

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::ThreadSummary;
    use dive_store::SqliteStore;

    /// Minimal real ACP v1 JSON-RPC 2.0 NDJSON mock agent in Python for end-to-end testing of
    /// `AcpSessionManager` in-session provider switching, delta handoffs, resume failure fallback,
    /// budget exhaustion fallback, and start-time session loss recovery.
    const MOCK_ACP_PY: &str = r#"
import sys, json, os

log_path = os.environ["MOCK_ACP_LOG"]
agent_tag = os.environ.get("MOCK_ACP_TAG", "agent")
fail_resume = os.environ.get("MOCK_ACP_FAIL_RESUME", "0") == "1"
fail_prompt_once_flag = os.environ.get("MOCK_ACP_FAIL_PROMPT_ONCE", "")
counter = 0

def write_msg(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def record(ev):
    with open(log_path, "a") as f:
        f.write(json.dumps(ev) + "\n")

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        write_msg({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": agent_tag, "version": "0.1.0"},
                "agentCapabilities": {
                    "loadSession": True,
                    "promptCapabilities": {"image": False, "embeddedContext": False},
                    "sessionCapabilities": {"resume": {}}
                }
            }
        })
    elif method == "session/new":
        counter += 1
        sid = f"{agent_tag}-sess-{os.getpid()}-{counter}"
        record({"op": "new", "agent": agent_tag, "sid": sid})
        write_msg({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid}})
    elif method == "session/resume" or method == "session/load":
        sid = params.get("sessionId")
        record({"op": method, "agent": agent_tag, "sid": sid, "fail": fail_resume})
        if fail_resume:
            write_msg({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "session not found"}})
        else:
            write_msg({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/set_config_option":
        write_msg({"jsonrpc": "2.0", "id": mid, "result": {"configOptions": []}})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        record({"op": "prompt", "agent": agent_tag, "sid": sid, "text": text})
        if fail_prompt_once_flag and not os.path.exists(fail_prompt_once_flag):
            with open(fail_prompt_once_flag, "w") as f:
                f.write("failed-once")
            write_msg({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "session not found"}})
            continue
        reply = f"[{agent_tag}@{sid}] ack"
        write_msg({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": reply}
                }
            }
        })
        write_msg({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
    else:
        write_msg({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}})
"#;

    fn mock_acp_provider(
        id: &str,
        log_path: &std::path::Path,
        extra_env: &[(&str, &str)],
        context_window: Option<u64>,
    ) -> StoredProvider {
        let mut env = BTreeMap::new();
        env.insert("MOCK_ACP_LOG".into(), log_path.display().to_string());
        env.insert("MOCK_ACP_TAG".into(), id.to_string());
        for (k, v) in extra_env {
            env.insert((*k).to_string(), (*v).to_string());
        }
        StoredProvider {
            id: id.to_string(),
            name: id.to_string(),
            protocol: ProviderProtocol::Acp,
            base_url: format!("acp://{id}"),
            api_key: String::new(),
            models: vec!["default".into()],
            preset_id: None,
            context_window,
            max_output_tokens: None,
            model_context_windows: BTreeMap::new(),
            model_protocols: BTreeMap::new(),
            acp_command: Some("python3".into()),
            acp_args: vec!["-u".into(), "-c".into(), MOCK_ACP_PY.to_string()],
            acp_env: env,
        }
    }

    fn read_mock_log(path: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn seed_empty_thread(store: &SqliteStore, cwd: &std::path::Path) -> ThreadId {
        let tid = ThreadId::new();
        let now = Utc::now();
        store
            .upsert_thread(&ThreadSummary {
                id: tid,
                title: "ACP Handoff E2E".into(),
                worktree: Some(cwd.display().to_string()),
                project_root: Some(cwd.display().to_string()),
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
            })
            .unwrap();
        tid
    }

    #[tokio::test]
    async fn acp_in_session_switch_full_and_delta_plus_resume_failure_and_crash_recovery() {
        let dir = std::env::temp_dir().join(format!("dive-acp-handoff-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("acp.jsonl");
        let store: Arc<dyn EventStore> = Arc::new(SqliteStore::open_in_memory().unwrap());
        let tid = seed_empty_thread(
            // downcast not needed: seed directly via trait
            &SqliteStore::open_in_memory().unwrap(),
            &dir,
        );
        // Upsert thread into the real test store.
        let now = Utc::now();
        store
            .upsert_thread(&ThreadSummary {
                id: tid,
                title: "ACP Handoff E2E".into(),
                worktree: Some(dir.display().to_string()),
                project_root: Some(dir.display().to_string()),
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
            })
            .unwrap();

        let mgr = AcpSessionManager::new();
        let whale = WhaleId("aa".repeat(32));
        let prov_a = mock_acp_provider("prov-a", &log_path, &[], Some(128_000));
        let prov_b = mock_acp_provider("prov-b", &log_path, &[], Some(128_000));

        // 1. Turn 1 on Provider A: fresh session, no handoff envelope.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ans1 = mgr
            .run_turn(
                store.clone(),
                whale.clone(),
                tid,
                &prov_a,
                "default",
                dir.clone(),
                SandboxMode::WorktreeOnly,
                "TURN_ONE_ALPHA".into(),
                vec![],
                vec![],
                tx,
                None,
            )
            .await
            .unwrap();
        assert!(ans1.contains("prov-a"));

        // 2. Turn 2 switches in-session to Provider B: receives FullThread handoff containing Turn 1!
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ans2 = mgr
            .run_turn(
                store.clone(),
                whale.clone(),
                tid,
                &prov_b,
                "default",
                dir.clone(),
                SandboxMode::WorktreeOnly,
                "TURN_TWO_BETA".into(),
                vec![],
                vec![],
                tx,
                None,
            )
            .await
            .unwrap();
        assert!(ans2.contains("prov-b"));
        let mut saw_full = false;
        while let Ok(msg) = rx.try_recv() {
            if let LocalIpcResponse::StreamChunk {
                chunk: TurnStreamChunk::ContextHandoff(h),
                ..
            } = msg
            {
                assert_eq!(h.strategy, ContextHandoffStrategy::FullThread);
                assert_eq!(h.from_provider.as_deref(), Some("prov-a"));
                saw_full = true;
            }
        }
        assert!(saw_full, "expected FullThread handoff chunk on A -> B switch");

        let prompts: Vec<String> = read_mock_log(&log_path)
            .into_iter()
            .filter(|v| v["op"] == "prompt")
            .map(|v| v["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("TURN_ONE_ALPHA"));
        assert!(prompts[1].contains("TURN_TWO_BETA"));
        assert!(prompts[1].contains("full_thread_summary"));

        // 3. Turn 3 switches BACK to Provider A (still alive!): receives DeltaSinceLastSeen
        // containing ONLY Turn 2 (NOT repeating Turn 1)!
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = mgr
            .run_turn(
                store.clone(),
                whale.clone(),
                tid,
                &prov_a,
                "default",
                dir.clone(),
                SandboxMode::WorktreeOnly,
                "TURN_THREE_RETURN".into(),
                vec![],
                vec![],
                tx,
                None,
            )
            .await
            .unwrap();
        let mut saw_delta = false;
        while let Ok(msg) = rx.try_recv() {
            if let LocalIpcResponse::StreamChunk {
                chunk: TurnStreamChunk::ContextHandoff(h),
                ..
            } = msg
            {
                assert_eq!(h.strategy, ContextHandoffStrategy::DeltaSinceLastSeen);
                saw_delta = true;
            }
        }
        assert!(saw_delta, "expected DeltaSinceLastSeen on A -> B -> A switch");

        let prompts: Vec<String> = read_mock_log(&log_path)
            .into_iter()
            .filter(|v| v["op"] == "prompt")
            .map(|v| v["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(prompts.len(), 3);
        assert!(prompts[2].contains("delta_since_target_last_seen"));
        assert!(prompts[2].contains("TURN_TWO_BETA"));
        assert!(!prompts[2].contains("TURN_ONE_ALPHA"));

        // 4. Simulate daemon restart + unrecoverable `session/resume` failure -> RecoveryFallback!
        mgr.evict_thread(tid).await;
        let prov_a_fail_resume = mock_acp_provider(
            "prov-a",
            &log_path,
            &[("MOCK_ACP_FAIL_RESUME", "1")],
            Some(128_000),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = mgr
            .run_turn(
                store.clone(),
                whale.clone(),
                tid,
                &prov_a_fail_resume,
                "default",
                dir.clone(),
                SandboxMode::WorktreeOnly,
                "TURN_FOUR_AFTER_RESTART".into(),
                vec![],
                vec![],
                tx,
                None,
            )
            .await
            .unwrap();
        let mut saw_recovery = false;
        while let Ok(msg) = rx.try_recv() {
            if let LocalIpcResponse::StreamChunk {
                chunk: TurnStreamChunk::ContextHandoff(h),
                ..
            } = msg
            {
                assert_eq!(h.strategy, ContextHandoffStrategy::RecoveryFallback);
                assert_eq!(h.reason.as_deref(), Some("resume_failed"));
                saw_recovery = true;
            }
        }
        assert!(saw_recovery, "expected RecoveryFallback after resume failure");

        let prompts: Vec<String> = read_mock_log(&log_path)
            .into_iter()
            .filter(|v| v["op"] == "prompt")
            .map(|v| v["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(prompts.len(), 4);
        assert!(prompts[3].contains("TURN_ONE_ALPHA"));
        assert!(prompts[3].contains("TURN_TWO_BETA"));
        assert!(prompts[3].contains("TURN_THREE_RETURN"));

        // 5. Simulate start-time session loss (`session/prompt` fails with `session not found`) ->
        // automatic `recoverLostNativeSession` opens a fresh session & retries transparently!
        mgr.evict_thread(tid).await;
        let fail_flag = dir.join("fail-once.flag");
        let prov_a_crash_once = mock_acp_provider(
            "prov-a",
            &log_path,
            &[("MOCK_ACP_FAIL_PROMPT_ONCE", fail_flag.to_str().unwrap())],
            Some(128_000),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ans5 = mgr
            .run_turn(
                store.clone(),
                whale.clone(),
                tid,
                &prov_a_crash_once,
                "default",
                dir.clone(),
                SandboxMode::WorktreeOnly,
                "TURN_FIVE_AUTO_RECOVER".into(),
                vec![],
                vec![],
                tx,
                None,
            )
            .await
            .unwrap();
        assert!(ans5.contains("prov-a"));
        let mut saw_start_loss_recovery = false;
        while let Ok(msg) = rx.try_recv() {
            if let LocalIpcResponse::StreamChunk {
                chunk: TurnStreamChunk::ContextHandoff(h),
                ..
            } = msg
                && h.reason.as_deref() == Some("native_session_lost_on_start")
            {
                assert_eq!(h.strategy, ContextHandoffStrategy::RecoveryFallback);
                saw_start_loss_recovery = true;
            }
        }
        assert!(
            saw_start_loss_recovery,
            "expected automatic native_session_lost_on_start recovery retry"
        );

        // 6. Simulate `handoff_budget_exhausted` on A -> B -> A when A's remaining context
        // window is too small to fit the delta -> opens fresh session with RecoveryFallback!
        let tight_tid = ThreadId::new();
        store
            .upsert_thread(&ThreadSummary {
                id: tight_tid,
                title: "Budget Exhaustion E2E".into(),
                worktree: Some(dir.display().to_string()),
                project_root: Some(dir.display().to_string()),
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
            })
            .unwrap();
        let tight_log = dir.join("tight.jsonl");
        let tight_a = mock_acp_provider("tight-a", &tight_log, &[], Some(18_000));
        let tight_b = mock_acp_provider("tight-b", &tight_log, &[], Some(128_000));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        mgr.run_turn(
            store.clone(),
            whale.clone(),
            tight_tid,
            &tight_a,
            "default",
            dir.clone(),
            SandboxMode::WorktreeOnly,
            format!("BIG_SEED {}", "a".repeat(40_000)),
            vec![],
            vec![],
            tx,
            None,
        )
        .await
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        mgr.run_turn(
            store.clone(),
            whale.clone(),
            tight_tid,
            &tight_b,
            "default",
            dir.clone(),
            SandboxMode::WorktreeOnly,
            "INTERVENING_TURN_ON_B".into(),
            vec![],
            vec![],
            tx,
            None,
        )
        .await
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        mgr.run_turn(
            store.clone(),
            whale,
            tight_tid,
            &tight_a,
            "default",
            dir.clone(),
            SandboxMode::WorktreeOnly,
            "RETURN_WITH_EXHAUSTED_BUDGET".into(),
            vec![],
            vec![],
            tx,
            None,
        )
        .await
        .unwrap();
        let mut saw_budget_fallback = false;
        while let Ok(msg) = rx.try_recv() {
            if let LocalIpcResponse::StreamChunk {
                chunk: TurnStreamChunk::ContextHandoff(h),
                ..
            } = msg
                && h.reason.as_deref() == Some("handoff_budget_exhausted")
            {
                assert_eq!(h.strategy, ContextHandoffStrategy::RecoveryFallback);
                saw_budget_fallback = true;
            }
        }
        assert!(
            saw_budget_fallback,
            "expected RecoveryFallback when delta exceeds remaining native session context budget"
        );

        mgr.evict_thread(tight_tid).await;
        mgr.evict_thread(tid).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

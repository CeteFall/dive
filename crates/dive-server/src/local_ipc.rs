use crate::{WhaleDaemon, read_lock, write_lock};
use dive_harness::{
    CancelSignal, HarnessEngine, ToolRegistry, register_acp_delegate_tool,
    register_default_tools_with_jobs, register_subagent_tool, register_web_tools,
};
use dive_llm::{CompletionRequest, ModelProvider};
use dive_net::WhaleNetwork;
use dive_proto::{
    ImageAttachment, InferenceMessage, LocalIpcRequest, LocalIpcResponse, ModelRole,
    ReasoningEffort, RpcError, SandboxMode, ThreadEvent, ThreadId, ThreadSummary, TurnStreamChunk,
    WhaleActivity,
};
use dive_sandbox::{LocalProcessSandbox, SandboxPolicy};
use dive_store::EventStore;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

impl WhaleDaemon {
    pub async fn generate_thread_title(
        &self,
        thread_id: ThreadId,
    ) -> Result<ThreadSummary, String> {
        let events = self
            .run_store(move |s| s.load_events(thread_id))
            .await
            .map_err(|e| e.to_string())?;

        let mut snippets = Vec::new();
        let mut first_user_prompt: Option<String> = None;
        for ev in &events {
            match ev {
                ThreadEvent::UserMessage {
                    content,
                    images,
                    files,
                    ..
                } => {
                    let effective = format_user_snippet(content, images, files);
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
                .run_store(move |s| s.get_thread(thread_id))
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "thread not found".into());
        }

        let llm = read_lock(&self.llm).clone();
        let model = read_lock(&self.llm_config).default_model.clone();

        complete_thread_title(
            llm,
            model,
            self.store.clone(),
            thread_id,
            snippets.join("\n\n"),
            first_user_prompt,
        )
        .await
    }

    pub async fn run_local_prompt(
        &self,
        thread_id: ThreadId,
        prompt: String,
        images: Vec<ImageAttachment>,
        files: Vec<dive_proto::FileAttachment>,
    ) -> Result<String, String> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        self.run_local_prompt_streaming(thread_id, prompt, images, files, tx, None)
            .await
    }

    pub async fn run_local_prompt_streaming(
        &self,
        thread_id: ThreadId,
        prompt: String,
        images: Vec<ImageAttachment>,
        files: Vec<dive_proto::FileAttachment>,
        tx: tokio::sync::mpsc::UnboundedSender<LocalIpcResponse>,
        cancel: Option<CancelSignal>,
    ) -> Result<String, String> {
        // Any new message on a settled or snoozed thread reactivates it (T3 Code semantics).
        let thread_summary = self
            .run_store(move |s| s.get_thread(thread_id))
            .await
            .ok()
            .flatten();
        if thread_summary.as_ref().is_some_and(|s| s.archived) {
            let _ = self
                .run_store(move |s| s.set_thread_archived(thread_id, false))
                .await;
        }
        if thread_summary
            .as_ref()
            .is_some_and(|s| s.snoozed_until.is_some())
        {
            let _ = self
                .run_store(move |s| s.set_thread_snoozed(thread_id, None))
                .await;
        }

        let prior_user_msgs = self
            .run_store(move |s| s.load_events(thread_id))
            .await
            .map(|evs| {
                evs.iter()
                    .filter(|e| matches!(e, ThreadEvent::UserMessage { .. }))
                    .count()
            })
            .unwrap_or(0);

        // Start title generation immediately on the first user message in parallel with the turn.
        let title_task = if prior_user_msgs == 0 {
            let effective = format_user_snippet(&prompt, &images, &files);
            let clipped: String = effective.chars().take(320).collect();
            let llm = read_lock(&self.llm).clone();
            let model = read_lock(&self.llm_config).default_model.clone();
            let store = self.store.clone();
            let tx_title = tx.clone();
            let _ = tx_title.send(LocalIpcResponse::StreamChunk {
                thread_id,
                chunk: TurnStreamChunk::TitleGenerating,
            });
            Some(tokio::spawn(async move {
                if let Ok(summary) = complete_thread_title(
                    llm,
                    model,
                    store,
                    thread_id,
                    format!("User: {clipped}"),
                    Some(effective),
                )
                .await
                {
                    let _ = tx_title.send(LocalIpcResponse::StreamChunk {
                        thread_id,
                        chunk: TurnStreamChunk::TitleUpdated(summary),
                    });
                }
            }))
        } else {
            None
        };

        let (
            sandbox_mode,
            effort,
            active_model,
            active_provider,
            active_context_window,
            active_max_output_tokens,
        ) = {
            let st = read_lock(&self.runtime_state);
            (
                st.sandbox_mode,
                st.reasoning_effort,
                st.active_model.clone(),
                st.active_provider().clone(),
                st.active_context_window(),
                st.active_max_output_tokens(),
            )
        };
        let active_provider_name = active_provider.name.clone();
        self.set_local_activity(
            WhaleActivity::DeepThinking,
            Some(format!("{active_provider_name} reasoning...")),
        );

        let thread_worktree = thread_summary
            .and_then(|s| s.worktree)
            .filter(|w| !w.trim().is_empty());

        // If the active provider speaks ACP (e.g. agy, pi, opencode, codex, claude, custom),
        // dispatch the turn directly through `AcpSessionManager` over stdio JSON-RPC 2.0.
        if active_provider.protocol.is_acp() {
            let cwd = thread_worktree
                .map(PathBuf::from)
                .unwrap_or_else(|| self.worktree_root.clone());
            let thread_lock = self.thread_turn_lock(thread_id);
            let _turn_guard = if let Some(sig) = cancel.as_ref() {
                tokio::select! {
                    biased;
                    _ = sig.cancelled() => return Err("turn cancelled".into()),
                    g = thread_lock.lock() => g,
                }
            } else {
                thread_lock.lock().await
            };

            let res = self
                .acp_sessions
                .run_turn(
                    self.store.clone(),
                    self.whale_id(),
                    thread_id,
                    &active_provider,
                    &active_model,
                    cwd,
                    sandbox_mode,
                    prompt,
                    images,
                    files,
                    tx,
                    cancel,
                )
                .await;
            self.set_local_activity(WhaleActivity::Idle, Some("Ready".into()));
            if let Some(handle) = title_task {
                if res.is_ok() {
                    let _ = handle.await;
                } else {
                    handle.abort();
                }
            }
            return res;
        }

        let (policy, harness) = if let Some(wt_path) = thread_worktree {
            let root = PathBuf::from(wt_path);
            let policy = match sandbox_mode {
                SandboxMode::ReadOnly => SandboxPolicy::read_only(root.clone()),
                SandboxMode::WorktreeOnly => SandboxPolicy::strict(root.clone()),
                SandboxMode::FullAccess => SandboxPolicy::full_access(root.clone()),
            };
            let rules = load_project_rules(&root);
            let llm: Arc<dyn ModelProvider> = read_lock(&self.llm).clone();
            let sandbox: Arc<dyn dive_sandbox::SandboxRunner> = Arc::new(LocalProcessSandbox);
            let mut registry = ToolRegistry::new();
            register_default_tools_with_jobs(&mut registry, self.jobs.clone());
            register_web_tools(&mut registry, llm.clone());
            register_acp_delegate_tool(&mut registry, self.configured_acp_agent_resolver());
            let subagents = register_subagent_tool(
                &mut registry,
                llm.clone(),
                sandbox.clone(),
                active_model.clone(),
                effort,
            );
            subagents.set_parent_store(self.store.clone());
            subagents.set_host_env(crate::cached_host_environment_summary());
            subagents.set_context_window(Some(active_context_window));
            subagents.set_max_output_tokens(active_max_output_tokens);
            {
                let tx_sub = tx.clone();
                let store_sub = self.store.clone();
                let seen_started = Arc::new(std::sync::Mutex::new(std::collections::HashSet::<
                    String,
                >::new()));
                subagents.set_observer(Arc::new(move |activity| {
                    let is_terminal =
                        !matches!(activity.status, dive_proto::SubagentRunStatus::Running);
                    let first_start = !is_terminal
                        && seen_started
                            .lock()
                            .map(|mut s| s.insert(activity.subagent_id.clone()))
                            .unwrap_or(false);
                    if first_start || is_terminal {
                        let _ = store_sub.append_event(
                            thread_id,
                            &ThreadEvent::SubagentUpdated {
                                thread_id,
                                activity: activity.clone(),
                                timestamp: chrono::Utc::now(),
                            },
                        );
                    }
                    let _ = tx_sub.send(LocalIpcResponse::StreamChunk {
                        thread_id,
                        chunk: TurnStreamChunk::SubagentUpdated(activity),
                    });
                }));
            }
            if let Ok(mut map) = self.active_subagents.lock() {
                map.insert(thread_id, subagents.clone());
            }
            let harness = Arc::new(
                HarnessEngine::new(
                    llm,
                    sandbox,
                    self.store.clone(),
                    registry,
                    crate::build_agent_system_prompt(Some(&root), rules.as_deref()),
                    active_model,
                )
                .with_reasoning_effort(effort)
                .with_context_window(Some(active_context_window))
                .with_max_output_tokens(active_max_output_tokens)
                .with_job_registry(self.jobs.clone())
                .with_subagent_registry(subagents),
            );
            (policy, harness)
        } else {
            let llm: Arc<dyn ModelProvider> = read_lock(&self.llm).clone();
            let mut web_registry = ToolRegistry::new();
            register_web_tools(&mut web_registry, llm.clone());
            let no_project_harness = Arc::new(
                HarnessEngine::new(
                    llm,
                    Arc::new(LocalProcessSandbox),
                    self.store.clone(),
                    web_registry,
                    "You are Dive, a DeepSeek-native coding assistant running in No Project mode (no local workspace directory is attached). Use `web_search` and `web_fetch` when the user asks about external projects, documentation, APIs, or current information.",
                    active_model,
                )
                .with_reasoning_effort(effort)
                .with_context_window(Some(active_context_window))
                .with_max_output_tokens(active_max_output_tokens),
            );
            (
                SandboxPolicy::read_only(self.worktree_root.clone()),
                no_project_harness,
            )
        };
        let thread_lock = self.thread_turn_lock(thread_id);
        let _turn_guard = if let Some(sig) = cancel.as_ref() {
            tokio::select! {
                biased;
                _ = sig.cancelled() => return Err("turn cancelled".into()),
                g = thread_lock.lock() => g,
            }
        } else {
            thread_lock.lock().await
        };

        let tx_chunks = tx.clone();
        let res = harness
            .run_turn_cancellable(
                thread_id,
                self.whale_id(),
                prompt,
                images,
                files,
                &policy,
                None,
                cancel.as_ref(),
                &move |chunk| {
                    let _ = tx_chunks.send(LocalIpcResponse::StreamChunk { thread_id, chunk });
                },
            )
            .await
            .map_err(|e| e.to_string());
        if let Ok(mut map) = self.active_subagents.lock()
            && let Some(subs) = map.remove(&thread_id)
        {
            subs.cancel_all();
        }
        self.set_local_activity(WhaleActivity::Idle, Some("Ready".into()));

        if let Some(handle) = title_task {
            if res.is_ok() {
                let _ = handle.await;
            } else {
                handle.abort();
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
        let store_err = |message: String| {
            LocalIpcResponse::Error(RpcError {
                code: "STORE_ERROR".into(),
                message,
            })
        };
        let err_resp = |code: &str, message: String| {
            LocalIpcResponse::Error(RpcError {
                code: code.into(),
                message,
            })
        };

        match req {
            LocalIpcRequest::Authenticate { .. } => LocalIpcResponse::Ok,
            LocalIpcRequest::Ping => LocalIpcResponse::Pong,
            LocalIpcRequest::Status => {
                let direct_addrs = network
                    .map(|n| {
                        n.direct_addrs()
                            .into_iter()
                            .map(|a| a.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                LocalIpcResponse::Status {
                    profile: self.profile(),
                    islands: self.islands(),
                    direct_addrs,
                    remote_listen_addr: self.remote_listen_addr(),
                }
            }
            LocalIpcRequest::GetRemotePairingInfo => {
                LocalIpcResponse::RemotePairingInfo(self.remote_pairing_bundle())
            }
            LocalIpcRequest::ListThreads => self
                .run_store(|s| s.list_threads())
                .await
                .map_or_else(store_err, LocalIpcResponse::Threads),
            LocalIpcRequest::GetThreadEvents { thread_id } => self
                .run_store(move |s| s.load_events(thread_id))
                .await
                .map_or_else(store_err, LocalIpcResponse::ThreadEvents),
            LocalIpcRequest::CreateThread {
                title,
                worktree,
                project_root,
                worktree_branch,
                managed_worktree,
                create_worktree,
                base_ref,
                shared_in_ocean,
            } => {
                let managed_root = self.managed_worktrees_root();
                let (final_wt, final_proj_root, final_branch, final_managed) = if create_worktree {
                    let Some(repo_src) = project_root.clone().or_else(|| worktree.clone()) else {
                        return err_resp(
                            "WORKTREE_ERROR",
                            "cannot create a Git worktree without a project directory".into(),
                        );
                    };
                    let title_hint = title.clone();
                    let branch_opt = worktree_branch.clone();
                    let base_opt = base_ref.clone();
                    let repo_path = PathBuf::from(&repo_src);
                    let mroot = managed_root.clone();
                    match run_worktree_op(move || {
                        let main_root = crate::worktree::resolve_main_worktree_root(&repo_path)?;
                        let info = crate::worktree::create_worktree(
                            &main_root,
                            &mroot,
                            branch_opt.as_deref(),
                            base_opt.as_deref(),
                            Some(&title_hint),
                        )?;
                        Ok((main_root.display().to_string(), info))
                    })
                    .await
                    {
                        Ok((main_root, info)) => (
                            Some(info.path),
                            Some(project_root.unwrap_or(main_root)),
                            info.branch,
                            true,
                        ),
                        Err(m) => return err_resp("WORKTREE_ERROR", m),
                    }
                } else if let Some(ref wt_str) = worktree
                    && project_root.is_none()
                {
                    let wt_path = PathBuf::from(wt_str);
                    let mroot = managed_root.clone();
                    if let Ok(Some((main_root, br, is_m))) = run_worktree_op(move || {
                        Ok(crate::worktree::inspect_linked_worktree(&wt_path, &mroot))
                    })
                    .await
                    {
                        (
                            worktree,
                            Some(main_root),
                            worktree_branch.or(br),
                            managed_worktree || is_m,
                        )
                    } else {
                        (worktree, project_root, worktree_branch, managed_worktree)
                    }
                } else {
                    (worktree, project_root, worktree_branch, managed_worktree)
                };

                let res = self
                    .run_store(move |s| {
                        let now = chrono::Utc::now();
                        let summary = ThreadSummary {
                            id: ThreadId::new(),
                            title,
                            worktree: final_wt,
                            project_root: final_proj_root,
                            worktree_branch: final_branch,
                            managed_worktree: final_managed,
                            shared_in_ocean,
                            pinned: false,
                            archived: false,
                            snoozed_until: None,
                            created_at: now,
                            updated_at: now,
                        };
                        s.upsert_thread(&summary)?;
                        Ok(summary)
                    })
                    .await;
                res.map_or_else(store_err, LocalIpcResponse::ThreadCreated)
            }
            LocalIpcRequest::RenameThread { thread_id, title } => {
                let cleaned = title.trim().to_string();
                if cleaned.is_empty() {
                    return err_resp("INVALID_TITLE", "Thread title cannot be empty".into());
                }
                self.run_store(move |s| s.rename_thread(thread_id, &cleaned))
                    .await
                    .map_or_else(store_err, LocalIpcResponse::ThreadUpdated)
            }
            LocalIpcRequest::GenerateThreadTitle { thread_id } => {
                self.generate_thread_title(thread_id).await.map_or_else(
                    |m| err_resp("TITLE_ERROR", m),
                    LocalIpcResponse::ThreadUpdated,
                )
            }
            LocalIpcRequest::SetThreadPinned { thread_id, pinned } => self
                .run_store(move |s| s.set_thread_pinned(thread_id, pinned))
                .await
                .map_or_else(store_err, LocalIpcResponse::ThreadUpdated),
            LocalIpcRequest::SetThreadArchived {
                thread_id,
                archived,
            } => self
                .run_store(move |s| s.set_thread_archived(thread_id, archived))
                .await
                .map_or_else(store_err, LocalIpcResponse::ThreadUpdated),
            LocalIpcRequest::SetThreadSnoozed {
                thread_id,
                snoozed_until,
            } => self
                .run_store(move |s| s.set_thread_snoozed(thread_id, snoozed_until))
                .await
                .map_or_else(store_err, LocalIpcResponse::ThreadUpdated),
            LocalIpcRequest::SetThreadShared {
                thread_id,
                shared_in_ocean,
            } => self
                .run_store(move |s| s.set_thread_shared(thread_id, shared_in_ocean))
                .await
                .map_or_else(store_err, LocalIpcResponse::ThreadUpdated),
            LocalIpcRequest::DuplicateThread { thread_id } => self
                .run_store(move |s| s.duplicate_thread(thread_id))
                .await
                .map_or_else(store_err, LocalIpcResponse::ThreadCreated),
            LocalIpcRequest::DeleteThread {
                thread_id,
                remove_worktree,
            } => {
                if remove_worktree {
                    let managed_root = self.managed_worktrees_root();
                    let cleanup_target = self
                        .run_store(move |s| {
                            let target = s.get_thread(thread_id)?;
                            let all = s.list_threads()?;
                            Ok((target, all))
                        })
                        .await;
                    if let Ok((Some(thread), all_threads)) = cleanup_target
                        && thread.managed_worktree
                        && let Some(wt_path) = thread.worktree.as_deref()
                    {
                        let shared_by_other = all_threads
                            .iter()
                            .any(|t| t.id != thread_id && t.worktree.as_deref() == Some(wt_path));
                        if !shared_by_other {
                            let repo =
                                PathBuf::from(thread.project_root.as_deref().unwrap_or(wt_path));
                            let wt = PathBuf::from(wt_path);
                            if wt.exists()
                                && let Err(m) = run_worktree_op(move || {
                                    crate::worktree::remove_worktree(
                                        &repo,
                                        &managed_root,
                                        &wt,
                                        false,
                                        true,
                                    )
                                })
                                .await
                            {
                                return err_resp("WORKTREE_ERROR", m);
                            }
                        }
                    }
                }
                self.acp_sessions.evict_thread(thread_id).await;
                self.run_store(move |s| s.delete_thread(thread_id))
                    .await
                    .map_or_else(store_err, |()| LocalIpcResponse::Ok)
            }
            LocalIpcRequest::SendPrompt {
                thread_id,
                prompt,
                images,
                files,
            }
            | LocalIpcRequest::SendPromptStream {
                thread_id,
                prompt,
                images,
                files,
            } => match self
                .run_local_prompt(thread_id, prompt, images, files)
                .await
            {
                Ok(answer) => LocalIpcResponse::TurnCompleted { thread_id, answer },
                Err(message) => err_resp("HARNESS_ERROR", message),
            },
            LocalIpcRequest::CancelSubagent {
                thread_id,
                subagent_id,
            } => {
                let cancelled = self
                    .active_subagents
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&thread_id).cloned())
                    .is_some_and(|reg| reg.cancel_by_id(&subagent_id));
                LocalIpcResponse::SubagentCancelled {
                    subagent_id,
                    cancelled,
                }
            }
            LocalIpcRequest::GrantPeer {
                peer,
                role,
                allowed_repos,
                require_host_approval,
            } => {
                write_lock(&self.policy_gate).grant_role(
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
                write_lock(&self.policy_gate).revoke(&peer);
                let _ = self.store.record_audit(
                    &self.whale_id(),
                    "acl.revoke",
                    &format!("revoked {peer}"),
                );
                LocalIpcResponse::Ok
            }
            LocalIpcRequest::ListPeers => {
                LocalIpcResponse::Peers(read_lock(&self.policy_gate).list_grants())
            }
            LocalIpcRequest::ListPresence => {
                LocalIpcResponse::Presence(read_lock(&self.presence).values().cloned().collect())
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
                let cfg = read_lock(&self.llm_config);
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
                self.select_provider(&provider_id, model).map_or_else(
                    |m| err_resp("PROVIDER_ERROR", m),
                    LocalIpcResponse::RuntimeSettings,
                )
            }
            LocalIpcRequest::SelectModel { model } => self.select_model(&model).map_or_else(
                |m| err_resp("MODEL_ERROR", m),
                LocalIpcResponse::RuntimeSettings,
            ),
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
                context_window,
                max_output_tokens,
                acp_command,
                acp_args,
                acp_env,
                make_active,
            } => {
                if !id.trim().is_empty() {
                    self.acp_sessions.evict_provider(id.trim()).await;
                }
                self.upsert_provider(
                    id,
                    name,
                    protocol,
                    base_url,
                    api_key,
                    models,
                    preset_id,
                    context_window,
                    max_output_tokens,
                    acp_command,
                    acp_args,
                    acp_env,
                    make_active,
                )
                .map_or_else(
                    |m| err_resp("PROVIDER_ERROR", m),
                    LocalIpcResponse::RuntimeSettings,
                )
            }
            LocalIpcRequest::DeleteProvider { id } => {
                self.acp_sessions.evict_provider(&id).await;
                self.delete_provider(&id).map_or_else(
                    |m| err_resp("PROVIDER_ERROR", m),
                    LocalIpcResponse::RuntimeSettings,
                )
            }
            LocalIpcRequest::FetchProviderModels {
                provider_id,
                protocol,
                base_url,
                api_key,
                acp_command,
                acp_args,
                acp_env,
            } => self
                .fetch_provider_models(
                    provider_id,
                    protocol,
                    base_url,
                    api_key,
                    acp_command,
                    acp_args,
                    acp_env,
                )
                .await
                .map_or_else(
                    |m| err_resp("PROVIDER_FETCH_ERROR", m),
                    LocalIpcResponse::ProviderModels,
                ),
            LocalIpcRequest::SelectProject { project_id } => {
                self.select_project(project_id).map_or_else(
                    |m| err_resp("PROJECT_ERROR", m),
                    LocalIpcResponse::RuntimeSettings,
                )
            }
            LocalIpcRequest::AddProject {
                path,
                name,
                make_active,
            } => self.add_project(path, name, make_active).map_or_else(
                |m| err_resp("PROJECT_ERROR", m),
                LocalIpcResponse::RuntimeSettings,
            ),
            LocalIpcRequest::RemoveProject { id } => self.remove_project(&id).map_or_else(
                |m| err_resp("PROJECT_ERROR", m),
                LocalIpcResponse::RuntimeSettings,
            ),
            LocalIpcRequest::ListWorktrees { project_path } => {
                let managed_root = self.managed_worktrees_root();
                let path = PathBuf::from(project_path);
                run_worktree_op(move || crate::worktree::list_worktrees(&path, &managed_root))
                    .await
                    .map_or_else(
                        |m| err_resp("WORKTREE_ERROR", m),
                        LocalIpcResponse::Worktrees,
                    )
            }
            LocalIpcRequest::CreateWorktree {
                project_path,
                branch,
                base_ref,
            } => {
                let managed_root = self.managed_worktrees_root();
                let path = PathBuf::from(project_path);
                run_worktree_op(move || {
                    crate::worktree::create_worktree(
                        &path,
                        &managed_root,
                        branch.as_deref(),
                        base_ref.as_deref(),
                        None,
                    )
                })
                .await
                .map_or_else(
                    |m| err_resp("WORKTREE_ERROR", m),
                    LocalIpcResponse::WorktreeCreated,
                )
            }
            LocalIpcRequest::RemoveWorktree {
                project_path,
                worktree_path,
                force,
                delete_branch,
            } => {
                let managed_root = self.managed_worktrees_root();
                let repo = PathBuf::from(project_path);
                let wt = PathBuf::from(worktree_path);
                run_worktree_op(move || {
                    crate::worktree::remove_worktree(
                        &repo,
                        &managed_root,
                        &wt,
                        force,
                        delete_branch,
                    )
                })
                .await
                .map_or_else(|m| err_resp("WORKTREE_ERROR", m), |()| LocalIpcResponse::Ok)
            }
            LocalIpcRequest::PruneWorktrees { project_path } => {
                let repo = PathBuf::from(project_path);
                run_worktree_op(move || crate::worktree::prune_worktrees(&repo))
                    .await
                    .map_or_else(|m| err_resp("WORKTREE_ERROR", m), |()| LocalIpcResponse::Ok)
            }
            LocalIpcRequest::ListApprovals => {
                LocalIpcResponse::Approvals(read_lock(&self.policy_gate).list_approvals())
            }
            LocalIpcRequest::DecideApproval {
                approval_id,
                decision,
            } => match self.decide_approval(approval_id, decision) {
                Ok(()) => LocalIpcResponse::Ok,
                Err(e) => err_resp("AUTH_ERROR", e.to_string()),
            },
            LocalIpcRequest::DialRemote {
                peer,
                islands,
                request,
            } => {
                let Some(net) = network else {
                    return err_resp("NETWORK_OFFLINE", "whale network is not running".into());
                };
                let timeout = match &request {
                    dive_proto::RpcRequest::Control { request: inner }
                        if matches!(
                            inner.as_ref(),
                            LocalIpcRequest::SendPrompt { .. }
                                | LocalIpcRequest::SendPromptStream { .. }
                                | LocalIpcRequest::FetchProviderModels { .. }
                                | LocalIpcRequest::GenerateThreadTitle { .. }
                        ) =>
                    {
                        std::time::Duration::from_secs(300)
                    }
                    _ => dive_net::DEFAULT_RPC_TIMEOUT,
                };
                match net
                    .call_rpc_with_timeout(&peer, &islands, &[], &request, timeout)
                    .await
                {
                    Ok(resp) => LocalIpcResponse::RemoteResponse(resp),
                    Err(e) => err_resp("NET_ERROR", e.to_string()),
                }
            }
        }
    }
}

async fn run_worktree_op<T, F>(op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|e| format!("worktree task panicked: {e}"))?
}

pub(crate) fn load_project_rules(root: &std::path::Path) -> Option<String> {
    for rel in ["AGENTS.md", ".dive/rules.md", "CLAUDE.md"] {
        let p = root.join(rel);
        if let Ok(raw) = std::fs::read_to_string(&p) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let capped: String = trimmed.chars().take(32_000).collect();
                return Some(capped);
            }
        }
    }
    None
}

fn format_user_snippet(
    content: &str,
    images: &[ImageAttachment],
    files: &[dive_proto::FileAttachment],
) -> String {
    let mut notes = Vec::new();
    if !images.is_empty() {
        notes.push(format!(
            "{} image{}",
            images.len(),
            if images.len() == 1 { "" } else { "s" }
        ));
    }
    if !files.is_empty() {
        let names: Vec<&str> = files.iter().take(3).map(|f| f.filename.as_str()).collect();
        let suffix = if files.len() > 3 {
            format!(", +{} more", files.len() - 3)
        } else {
            String::new()
        };
        notes.push(format!(
            "{} file{}: {}{suffix}",
            files.len(),
            if files.len() == 1 { "" } else { "s" },
            names.join(", ")
        ));
    }
    if notes.is_empty() {
        content.to_string()
    } else if content.trim().is_empty() {
        format!("[attached {}]", notes.join("; "))
    } else {
        format!("{content} [{}]", notes.join("; "))
    }
}

async fn complete_thread_title(
    llm: Arc<dyn ModelProvider>,
    model: String,
    store: Arc<dyn EventStore>,
    thread_id: ThreadId,
    prompt_body: String,
    fallback: Option<String>,
) -> Result<ThreadSummary, String> {
    let llm_resp = llm
        .complete(&CompletionRequest {
            model,
            system_prompt: "You generate short, clear titles for software engineering chat sessions. Output ONLY the title (3 to 6 words, same language as the user's message, no quotes, no markdown, no trailing punctuation).".into(),
            messages: vec![InferenceMessage::text(
                ModelRole::User,
                format!("Conversation:\n{prompt_body}\n\nTitle:"),
            )],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            max_tokens: Some(512),
            prompt_cache_key: None,
        })
        .await;

    let candidate = match llm_resp {
        Ok(resp) => clean_generated_title(&resp.content),
        Err(_) => String::new(),
    };

    let final_title = if !candidate.is_empty() {
        candidate
    } else if let Some(first) = fallback {
        clean_generated_title(&first)
    } else {
        "Untitled Session".into()
    };

    tokio::task::spawn_blocking(move || store.rename_thread(thread_id, &final_title))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn clean_generated_title(raw: &str) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let stripped = first_line
        .trim_start_matches(['#', '*', '-', '>', ' '])
        .trim_matches(['"', '\'', '`', '“', '”', '‘', '’', '*'])
        .trim_end_matches(['.', '。', '!', '！', ':', '：'])
        .trim();
    let mut out: String = stripped.chars().take(52).collect();
    if stripped.chars().count() > 52 {
        out.push('…');
    }
    out
}

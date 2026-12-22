pub mod acp_server;
pub mod acp_tool;
mod context;
pub mod handoff;
pub mod subagent;
pub mod thread_tools;
pub mod tools;

use async_trait::async_trait;
use chrono::Utc;
use context::{
    COMPACTION_SYSTEM_PROMPT, COMPACTION_TRIGGER_PCT, TokenCalibrator, active_event_window,
    build_deterministic_compaction_summary, effective_message_budget, estimate_messages_tokens,
    estimate_text_tokens, estimate_tool_schemas_tokens, events_to_messages,
    events_to_messages_with_refs, extract_session_refs, finalize_compaction_summary,
    hard_compaction_override_pct, model_context_window, render_events_for_compaction,
    should_persist_compaction, should_persist_mid_turn_compaction,
};
use dive_llm::{CompletionRequest, LlmError, ModelProvider, StreamDelta, ToolSchema};
use dive_proto::{
    FileAttachment, ImageAttachment, InferenceMessage, ModelRole, ReasoningEffort, ThreadEvent,
    ThreadId, ToolCall, ToolResult, TurnId, TurnStreamChunk, WhaleId,
};
use dive_sandbox::{JobRegistry, SandboxPolicy, SandboxRunner};
use dive_store::{EventStore, StoreError};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
pub use acp_server::{CoreAcpBackend, CoreAcpConfig, ModelResolver};
pub use acp_tool::{
    AcpAgentResolver, AcpDelegateTool, ConfiguredAcpAgent, SandboxAcpClientHandler,
    register_acp_delegate_tool,
};
pub use handoff::{
    DEFAULT_HANDOFF_TOKEN_CAP, HANDOFF_TOKEN_CAP_ENV, HandoffBudgetExhausted, HandoffBudgetInput,
    HistoricalItem, MAX_COMMAND_OUTPUT_CHARS, MAX_HANDOFF_TOKEN_CAP, PreparedHandoffPacket,
    SelectedHistory, ThreadReadQuery, attachment_token_allowance, estimate_handoff_tokens,
    events_since_context_boundary, extract_historical_items, handoff_budget, handoff_byte_cap,
    handoff_coverage, handoff_token_cap_from_env, is_fresh_context_command,
    is_slash_command_message, limit_command_output, make_fork_delta_summary,
    prepare_handoff_packet, quote_slash_commands, read_thread_timeline, render_historical_item,
    render_history, select_history, with_inline_context,
};
pub use subagent::{SubagentOutputTool, SubagentRegistry, SubagentTool, register_subagent_tool};
pub use thread_tools::{
    ThreadHandoffTool, ThreadListTool, ThreadReadTool, WorktreeHandoffHandler,
    WorktreeHandoffResult, WorktreeHandoffTool, register_thread_tools,
};
use thiserror::Error;
use tokio::sync::{Notify, Semaphore};
pub use tools::{
    EditFileTool, JobKillTool, JobListTool, JobOutputTool, ListDirTool, MultiEditTool,
    ReadFileTool, RunCommandTool, TodoWriteTool, WebFetchTool, WebSearchTool, WriteFileTool,
    register_default_tools, register_default_tools_with_jobs, register_web_tools,
};

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("llm error: {0}")]
    Llm(#[from] LlmError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("store worker failed: {0}")]
    StoreWorker(String),
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error("agent loop exceeded maximum steps ({0})")]
    MaxStepsExceeded(usize),
    #[error("turn cancelled")]
    Cancelled,
}

/// Lightweight cooperative cancellation handle shared between server/IPC and the agent loop.
#[derive(Clone, Default)]
pub struct CancelSignal {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

pub struct ToolContext<'a> {
    pub sandbox: &'a dyn SandboxRunner,
    pub policy: &'a SandboxPolicy,
    pub thread_id: Option<ThreadId>,
}

const DEFAULT_MAX_TOOL_CONCURRENCY: usize = 16;

#[async_trait]
pub trait Tool: Send + Sync {
    fn schema(&self) -> ToolSchema;
    fn is_read_only(&self) -> bool {
        false
    }
    /// Argument-aware read-only check used by SSE speculative prefetch and parallel dedup.
    fn is_read_only_call(&self, _args: &Value) -> bool {
        self.is_read_only()
    }
    /// Whether sibling calls in the same tool batch may execute concurrently in parallel.
    /// Defaults to `is_read_only_call(args)`; `subagent` overrides this to `true` so multiple
    /// delegated workers (including disjoint `workspace` workers) fan out concurrently.
    fn supports_parallel_batch(&self, args: &Value) -> bool {
        self.is_read_only_call(args)
    }
    /// Optional hook invoked at the start of a turn so stateful session tools (like `todo_write`)
    /// can hydrate from persisted thread events across turns and daemon restarts.
    fn sync_thread_history(&self, _thread_id: ThreadId, _events: &[ThreadEvent]) {}
    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String>;
}

/// Optional host authorization hook checked immediately before executing each tool call.
#[async_trait]
pub trait ToolAuthorizer: Send + Sync {
    async fn authorize(&self, tool_name: &str, args: &Value) -> Result<(), String>;
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.schema().name;
        self.tools.insert(name, tool);
    }

    pub fn schemas(&self) -> BTreeMap<String, ToolSchema> {
        self.tools
            .iter()
            .map(|(k, v)| (k.clone(), v.schema()))
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn sync_thread_history(&self, thread_id: ThreadId, events: &[ThreadEvent]) {
        for tool in self.tools.values() {
            tool.sync_thread_history(thread_id, events);
        }
    }
}

type PrefetchedResult = (ToolResult, chrono::DateTime<Utc>);
type PrefetchedMap =
    Arc<std::sync::Mutex<HashMap<String, tokio::task::JoinHandle<PrefetchedResult>>>>;

struct PrefetchGuard(PrefetchedMap);

impl Drop for PrefetchGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.0.lock() {
            for (_, handle) in map.drain() {
                handle.abort();
            }
        }
    }
}

fn is_recoverable_history_error(err: &LlmError) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("invalid_encrypted_content")
        || lower.contains("encrypted_content")
        || lower.contains("invalid signature")
        || lower.contains("thinking signature")
        || (lower.contains("thinking") && lower.contains("signature"))
        || lower.contains("reasoning_content")
}

fn result_looks_like_failure(res: &ToolResult) -> bool {
    if res.is_error {
        return true;
    }
    res.output
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("exit_code:"))
        .and_then(|rest| rest.trim().parse::<i32>().ok())
        .is_some_and(|code| code != 0)
}

#[derive(Default)]
struct DoomLoopTracker {
    last_sig: Option<String>,
    consecutive_fails: usize,
    nudged_for_sig: bool,
}

impl DoomLoopTracker {
    /// Observes a step's calls and results, returning a loop-guard reminder if the exact same
    /// failing tool call has repeated 3+ times consecutively.
    fn observe(&mut self, calls: &[ToolCall], results: &[PrefetchedResult]) -> Option<String> {
        let mut saw_success_mutation = false;
        let mut trigger_call: Option<String> = None;

        for (call, (res, _)) in calls.iter().zip(results.iter()) {
            let failed = result_looks_like_failure(res);
            if failed {
                let sig = format!("{}:{}", call.name, call.arguments_json.trim());
                if self.last_sig.as_deref() == Some(sig.as_str()) {
                    self.consecutive_fails += 1;
                } else {
                    self.last_sig = Some(sig);
                    self.consecutive_fails = 1;
                    self.nudged_for_sig = false;
                }
                if self.consecutive_fails >= 3 && !self.nudged_for_sig {
                    self.nudged_for_sig = true;
                    trigger_call = Some(call.name.clone());
                }
            } else if matches!(
                call.name.as_str(),
                "edit_file" | "multi_edit" | "write_file"
            ) {
                saw_success_mutation = true;
            }
        }

        if saw_success_mutation && trigger_call.is_none() {
            self.last_sig = None;
            self.consecutive_fails = 0;
            self.nudged_for_sig = false;
        }

        trigger_call.map(|name| {
            format!(
                "[loop-guard] `{name}` failed {} times in a row with identical arguments. Stop retrying identically; inspect the full error/file context or change approach.",
                self.consecutive_fails
            )
        })
    }
}

/// Pure, trait-injected Agent orchestration engine (Layer 2).
/// Never directly spawns OS processes or opens network sockets.
pub struct HarnessEngine {
    provider: Arc<dyn ModelProvider>,
    sandbox: Arc<dyn SandboxRunner>,
    store: Arc<dyn EventStore>,
    registry: ToolRegistry,
    tool_schemas: BTreeMap<String, ToolSchema>,
    system_prompt: String,
    model: String,
    reasoning_effort: ReasoningEffort,
    max_steps: Option<usize>,
    context_window_override: Option<usize>,
    max_output_tokens: Option<u32>,
    compaction_trigger_pct: usize,
    soft_compaction_tokens: Option<usize>,
    max_tool_concurrency: usize,
    job_registry: Option<Arc<JobRegistry>>,
    subagent_registry: Option<Arc<SubagentRegistry>>,
}

impl HarnessEngine {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        sandbox: Arc<dyn SandboxRunner>,
        store: Arc<dyn EventStore>,
        registry: ToolRegistry,
        system_prompt: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let tool_schemas = registry.schemas();
        Self {
            provider,
            sandbox,
            store,
            registry,
            tool_schemas,
            system_prompt: system_prompt.into(),
            model: model.into(),
            reasoning_effort: ReasoningEffort::Medium,
            max_steps: None,
            context_window_override: None,
            max_output_tokens: None,
            compaction_trigger_pct: COMPACTION_TRIGGER_PCT,
            soft_compaction_tokens: None,
            max_tool_concurrency: DEFAULT_MAX_TOOL_CONCURRENCY,
            job_registry: None,
            subagent_registry: None,
        }
    }

    pub fn with_job_registry(mut self, jobs: Arc<JobRegistry>) -> Self {
        self.job_registry = Some(jobs);
        self
    }

    pub fn with_subagent_registry(mut self, subagents: Arc<SubagentRegistry>) -> Self {
        self.subagent_registry = Some(subagents);
        self
    }

    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Optional upper bound on tool-loop steps per turn. `None` (default) lets the agent run
    /// until the model finishes naturally or the user cancels, matching `deepseek-harness` / T3.
    pub fn with_max_steps(mut self, max_steps: Option<usize>) -> Self {
        self.max_steps = max_steps;
        self
    }

    /// Optional explicit model context window override (in tokens).
    pub fn with_context_window(mut self, context_window: Option<usize>) -> Self {
        self.context_window_override = context_window;
        self
    }

    /// Optional explicit default `max_tokens` per completion step.
    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<u32>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    /// Optional auto-compaction trigger percentage of effective message budget (clamped `50..=95`,
    /// defaults to `80`).
    pub fn with_compaction_trigger_pct(mut self, pct: usize) -> Self {
        self.compaction_trigger_pct = pct.clamp(50, 95);
        self
    }

    /// Optional absolute soft token cap for proactive mid-turn compaction.
    /// Defaults to `None` (compacts strictly at `compaction_trigger_pct` of effective context budget).
    pub fn with_soft_compaction_tokens(mut self, cap: Option<usize>) -> Self {
        self.soft_compaction_tokens = cap;
        self
    }

    pub async fn run_turn(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        policy: &SandboxPolicy,
    ) -> Result<String, HarnessError> {
        self.run_turn_streaming_with_images(thread_id, author, prompt, Vec::new(), policy, &|_| {})
            .await
    }

    pub async fn run_turn_with_images(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        images: Vec<ImageAttachment>,
        policy: &SandboxPolicy,
    ) -> Result<String, HarnessError> {
        self.run_turn_streaming_with_images(thread_id, author, prompt, images, policy, &|_| {})
            .await
    }

    pub async fn run_turn_streaming(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        policy: &SandboxPolicy,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<String, HarnessError> {
        self.run_turn_streaming_with_images(thread_id, author, prompt, Vec::new(), policy, on_chunk)
            .await
    }

    pub async fn run_turn_streaming_with_images(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        images: Vec<ImageAttachment>,
        policy: &SandboxPolicy,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<String, HarnessError> {
        self.run_turn_authorized(
            thread_id,
            author,
            prompt,
            images,
            Vec::new(),
            policy,
            None,
            on_chunk,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn_authorized(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        images: Vec<ImageAttachment>,
        files: Vec<FileAttachment>,
        policy: &SandboxPolicy,
        authorizer: Option<&dyn ToolAuthorizer>,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<String, HarnessError> {
        self.run_turn_cancellable(
            thread_id, author, prompt, images, files, policy, authorizer, None, on_chunk,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn_cancellable(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        images: Vec<ImageAttachment>,
        files: Vec<FileAttachment>,
        policy: &SandboxPolicy,
        authorizer: Option<&dyn ToolAuthorizer>,
        cancel: Option<&CancelSignal>,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<String, HarnessError> {
        if cancel.is_some_and(CancelSignal::is_cancelled) {
            return Err(HarnessError::Cancelled);
        }

        let turn_id = TurnId::new();
        let prompt_str = prompt.into();
        let mut history = self.load_events_async(thread_id).await?;

        let context_window = self
            .context_window_override
            .unwrap_or_else(|| model_context_window(&self.model));
        let raw_budget =
            effective_message_budget(context_window, &self.system_prompt, &self.tool_schemas);
        let base_overhead_tokens = estimate_text_tokens(&self.system_prompt)
            + estimate_tool_schemas_tokens(&self.tool_schemas);
        let mut calibrator = TokenCalibrator::default();

        // Persist a prefix-stable compaction checkpoint BEFORE appending the new user turn
        // whenever active history + incoming prompt approaches the context budget.
        if let Some(compacted_events) = should_persist_compaction(
            &history,
            &prompt_str,
            images.len(),
            files.len(),
            raw_budget,
            self.compaction_trigger_pct,
        ) {
            let before_msgs = events_to_messages(&history, turn_id, usize::MAX / 2);
            let before_tokens = estimate_messages_tokens(&before_msgs) as u64;
            let summary = self
                .summarize_history_for_compaction(&history, cancel)
                .await?;
            let after_tokens = estimate_text_tokens(&summary) as u64 + 16;
            let compact_ev = ThreadEvent::Compacted {
                thread_id,
                turn_id,
                summary,
                compacted_events,
                estimated_tokens_before: before_tokens,
                estimated_tokens_after: after_tokens,
                timestamp: Utc::now(),
            };
            self.append_event_async(thread_id, compact_ev.clone())
                .await?;
            history.push(compact_ev);
            tracing::info!(
                thread_id = %thread_id.0,
                compacted_events,
                before_tokens,
                after_tokens,
                raw_budget,
                "persisted conversation compaction checkpoint"
            );
        }

        let user_ev = ThreadEvent::UserMessage {
            thread_id,
            turn_id,
            author,
            content: prompt_str,
            images,
            files,
            timestamp: Utc::now(),
        };
        self.append_event_async(thread_id, user_ev.clone()).await?;
        history.push(user_ev);

        let referenced_sessions = self
            .resolve_referenced_sessions_async(thread_id, &history)
            .await;

        let mut step = 0usize;
        let mut last_mid_turn_compact_step: Option<usize> = None;
        let mut loop_guard = DoomLoopTracker::default();
        self.registry.sync_thread_history(thread_id, &history);

        // Automatically cancel any still-running background subagents when this turn exits
        // (normal completion, step limit, cancellation, error, or dropped future) so orphan
        // workers never leak tokens or mutate workspace files after the parent turn finishes.
        struct SubagentTurnGuard(Option<Arc<SubagentRegistry>>);
        impl Drop for SubagentTurnGuard {
            fn drop(&mut self) {
                if let Some(ref subs) = self.0 {
                    subs.cancel_all();
                }
            }
        }
        let _subagent_turn_guard = SubagentTurnGuard(self.subagent_registry.clone());

        loop {
            if cancel.is_some_and(CancelSignal::is_cancelled) {
                return Err(HarnessError::Cancelled);
            }

            let step_budget = calibrator.adjusted_budget(raw_budget);

            // Proactive mid-turn compaction: when a long single-turn run approaches the context
            // limit (or the soft cap on 400K/1M models), persist a clean checkpoint once instead
            // of shredding fresh tool outputs, busting KV prefix cache, or letting context balloon.
            let adjusted_soft_cap = self
                .soft_compaction_tokens
                .map(|cap| calibrator.adjusted_budget(cap));
            let hard_override_pct = hard_compaction_override_pct(self.compaction_trigger_pct);
            let hard_override_tokens = (step_budget.saturating_mul(hard_override_pct) / 100) as u64;
            if step > 0
                && last_mid_turn_compact_step.is_none_or(|prev| step >= prev + 4)
                && let Some((compacted_events, before_tokens)) = should_persist_mid_turn_compaction(
                    &history,
                    turn_id,
                    step_budget,
                    adjusted_soft_cap,
                    self.compaction_trigger_pct,
                )
                && (last_mid_turn_compact_step.is_none_or(|prev| step >= prev + 10)
                    || before_tokens >= hard_override_tokens)
            {
                let summary = self
                    .summarize_history_for_compaction(&history, cancel)
                    .await?;
                let provisional_after = estimate_text_tokens(&summary) as u64 + 16;
                let mut compact_ev = ThreadEvent::Compacted {
                    thread_id,
                    turn_id,
                    summary,
                    compacted_events,
                    estimated_tokens_before: before_tokens,
                    estimated_tokens_after: provisional_after,
                    timestamp: Utc::now(),
                };
                history.push(compact_ev.clone());
                let after_tokens = estimate_messages_tokens(&events_to_messages_with_refs(
                    &history,
                    turn_id,
                    &referenced_sessions,
                    step_budget,
                )) as u64;
                if let ThreadEvent::Compacted {
                    estimated_tokens_after,
                    ..
                } = &mut compact_ev
                {
                    *estimated_tokens_after = after_tokens;
                }
                if let Some(ThreadEvent::Compacted {
                    estimated_tokens_after,
                    ..
                }) = history.last_mut()
                {
                    *estimated_tokens_after = after_tokens;
                }
                self.append_event_async(thread_id, compact_ev).await?;
                last_mid_turn_compact_step = Some(step);
                tracing::info!(
                    thread_id = %thread_id.0,
                    step,
                    compacted_events,
                    before_tokens,
                    after_tokens,
                    step_budget,
                    "persisted mid-turn compaction checkpoint"
                );
            }

            if let Some(limit) = self.max_steps
                && step >= limit
            {
                on_chunk(TurnStreamChunk::StepStarted { step });
                let mut messages = events_to_messages_with_refs(
                    &history,
                    turn_id,
                    &referenced_sessions,
                    step_budget,
                );
                messages.push(InferenceMessage::text(
                    ModelRole::User,
                    "You have reached the step budget for this turn. Stop calling tools and provide a concise final response summarizing what you found so far.",
                ));
                let synth_started = Instant::now();
                let synth_req = CompletionRequest {
                    model: self.model.clone(),
                    system_prompt: self.system_prompt.clone(),
                    messages,
                    tools: BTreeMap::new(),
                    enable_reasoning: self.reasoning_effort != ReasoningEffort::Off,
                    reasoning_effort: self.reasoning_effort,
                    max_tokens: self.max_output_tokens,
                    prompt_cache_key: Some(thread_id.0.to_string()),
                };
                if let Ok(resp) = self
                    .call_provider_cancellable(&synth_req, cancel, on_chunk)
                    .await
                {
                    let usage = resp.usage.map(|mut u| {
                        u.duration_ms = synth_started.elapsed().as_millis() as u64;
                        u
                    });
                    if let Some(u) = usage {
                        on_chunk(TurnStreamChunk::Usage(u));
                    }
                    if !resp.content.trim().is_empty() {
                        let asst_ev = ThreadEvent::AssistantMessage {
                            thread_id,
                            turn_id,
                            content: resp.content.clone(),
                            reasoning_summary: resp.reasoning_content,
                            usage,
                            timestamp: Utc::now(),
                        };
                        self.append_event_async(thread_id, asst_ev).await?;
                        return Ok(resp.content);
                    }
                }
                // Graceful fallback: persist a deterministic wrap-up instead of discarding work.
                let fallback = format!(
                    "Reached the step limit ({limit} steps). Summary of work completed in this turn:\n\n{}",
                    build_deterministic_compaction_summary(active_event_window(&history))
                );
                let asst_ev = ThreadEvent::AssistantMessage {
                    thread_id,
                    turn_id,
                    content: fallback.clone(),
                    reasoning_summary: None,
                    usage: None,
                    timestamp: Utc::now(),
                };
                self.append_event_async(thread_id, asst_ev).await?;
                return Ok(fallback);
            }

            on_chunk(TurnStreamChunk::StepStarted { step });
            let messages =
                events_to_messages_with_refs(&history, turn_id, &referenced_sessions, step_budget);
            let estimated_prompt_tokens =
                estimate_messages_tokens(&messages) + base_overhead_tokens;

            let step_started = Instant::now();
            let req = CompletionRequest {
                model: self.model.clone(),
                system_prompt: self.system_prompt.clone(),
                messages,
                tools: self.tool_schemas.clone(),
                enable_reasoning: self.reasoning_effort != ReasoningEffort::Off,
                reasoning_effort: self.reasoning_effort,
                max_tokens: self.max_output_tokens,
                prompt_cache_key: Some(thread_id.0.to_string()),
            };
            let prefetched: PrefetchedMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
            let _prefetch_guard = PrefetchGuard(prefetched.clone());
            let prefetch_target = authorizer
                .is_none()
                .then_some((prefetched.clone(), policy, Some(thread_id)));
            let resp = match self
                .call_provider_cancellable_with_prefetch(&req, cancel, prefetch_target, on_chunk)
                .await
            {
                Ok(r) => r,
                Err(HarnessError::Llm(err)) if is_recoverable_history_error(&err) => {
                    tracing::warn!(
                        thread_id = %thread_id.0,
                        error = %err,
                        "provider rejected prior encrypted reasoning/history; recovering with clean handoff replay"
                    );
                    let mut recovered_msgs = req.messages.clone();
                    for m in &mut recovered_msgs {
                        m.reasoning_signature = None;
                        if m.role == ModelRole::Assistant {
                            m.reasoning_content = None;
                        }
                    }
                    let recovered_req = CompletionRequest {
                        messages: recovered_msgs,
                        prompt_cache_key: None,
                        ..req.clone()
                    };
                    let handoff_id = uuid::Uuid::new_v4();
                    let notice = dive_proto::ContextHandoffNotice {
                        handoff_id,
                        strategy: dive_proto::ContextHandoffStrategy::RecoveryFallback,
                        from_provider: None,
                        from_model: None,
                        to_provider: "dive-core".into(),
                        to_model: Some(self.model.clone()),
                        reason: Some("rejected_native_history".into()),
                        selected_items: recovered_req.messages.len(),
                        omitted_items: 0,
                        covered_from_turn: 1,
                        covered_to_turn: 1,
                        summary: format!(
                            "Recovered context after provider rejected prior encrypted reasoning/history ({err})."
                        ),
                    };
                    on_chunk(TurnStreamChunk::ContextHandoff(notice.clone()));
                    let handoff_ev = ThreadEvent::ContextHandoff {
                        thread_id,
                        turn_id,
                        handoff_id,
                        strategy: dive_proto::ContextHandoffStrategy::RecoveryFallback,
                        from_provider: None,
                        from_model: None,
                        to_provider: "dive-core".into(),
                        to_model: Some(self.model.clone()),
                        source_thread_id: Some(thread_id),
                        reason: notice.reason,
                        selected_items: notice.selected_items,
                        omitted_items: 0,
                        omitted_item_ids: vec![],
                        covered_from_turn: 1,
                        covered_to_turn: 1,
                        delivery_status: dive_proto::ContextHandoffDeliveryStatus::Native,
                        summary: notice.summary,
                        timestamp: Utc::now(),
                    };
                    let _ = self.append_event_async(thread_id, handoff_ev.clone()).await;
                    history.push(handoff_ev);
                    let retry_prefetched: PrefetchedMap =
                        Arc::new(std::sync::Mutex::new(HashMap::new()));
                    let _retry_guard = PrefetchGuard(retry_prefetched.clone());
                    let retry_target = authorizer
                        .is_none()
                        .then_some((retry_prefetched.clone(), policy, Some(thread_id)));
                    self.call_provider_cancellable_with_prefetch(
                        &recovered_req,
                        cancel,
                        retry_target,
                        on_chunk,
                    )
                    .await?
                }
                Err(other) => return Err(other),
            };
            let step_usage = resp.usage.map(|mut u| {
                u.duration_ms = step_started.elapsed().as_millis() as u64;
                if u.cache_hit_tokens == 0
                    && let Some(hit) = resp.prompt_cache_hit_tokens
                {
                    u.cache_hit_tokens = u64::from(hit);
                }
                u
            });
            if let Some(u) = step_usage {
                if u.prompt_tokens > 0 {
                    calibrator.observe(estimated_prompt_tokens, u.prompt_tokens);
                    tracing::debug!(
                        thread_id = %thread_id.0,
                        step,
                        estimated_prompt_tokens,
                        actual_prompt_tokens = u.prompt_tokens,
                        cache_hit_tokens = u.cache_hit_tokens,
                        calibration_ratio = calibrator.ratio(),
                        step_budget,
                        "step token accounting"
                    );
                }
                on_chunk(TurnStreamChunk::Usage(u));
            }

            if resp.tool_calls.is_empty() {
                let asst_ev = ThreadEvent::AssistantMessage {
                    thread_id,
                    turn_id,
                    content: resp.content.clone(),
                    reasoning_summary: resp.reasoning_content,
                    usage: step_usage,
                    timestamp: Utc::now(),
                };
                self.append_event_async(thread_id, asst_ev).await?;
                return Ok(resp.content);
            }

            let step_brief = {
                let trimmed = resp.content.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            };
            let step_reasoning = resp.reasoning_content.clone();
            let step_signature = resp.reasoning_signature.clone();
            let mut inv_events = Vec::with_capacity(resp.tool_calls.len());
            for (idx, call) in resp.tool_calls.iter().enumerate() {
                on_chunk(TurnStreamChunk::ToolInvoked(call.clone()));
                inv_events.push(ThreadEvent::ToolInvoked {
                    thread_id,
                    turn_id,
                    call: call.clone(),
                    brief: if idx == 0 { step_brief.clone() } else { None },
                    reasoning_content: if idx == 0 {
                        step_reasoning.clone()
                    } else {
                        None
                    },
                    reasoning_signature: if idx == 0 {
                        step_signature.clone()
                    } else {
                        None
                    },
                    usage: if idx == 0 { step_usage } else { None },
                    timestamp: Utc::now(),
                });
            }
            self.append_events_async(thread_id, inv_events.clone())
                .await?;
            history.extend(inv_events);

            let (mut results, batch_cancelled) = self
                .execute_tool_batch_with_prefetch(
                    Some(thread_id),
                    &resp.tool_calls,
                    policy,
                    authorizer,
                    cancel,
                    Some(&prefetched),
                    on_chunk,
                )
                .await;

            // Append one-shot event-driven background completion notices and doom-loop guard
            // nudges ONLY onto the newest tool result of this batch (100% KV-cache safe).
            if !batch_cancelled && let Some((last_res, _)) = results.last_mut() {
                let mut notices = Vec::new();
                if let Some(ref jobs) = self.job_registry {
                    notices.extend(jobs.take_completed_notices());
                }
                if let Some(ref subs) = self.subagent_registry {
                    notices.extend(subs.take_completed_notices());
                }
                if !notices.is_empty() {
                    last_res
                        .output
                        .push_str(&format!("\n\n[background notice] {}", notices.join(" | ")));
                }
                if let Some(nudge) = loop_guard.observe(&resp.tool_calls, &results)
                    && let Some((tail_res, _)) = results.last_mut()
                {
                    tail_res.output.push_str(&format!("\n\n{nudge}"));
                }
            }

            let done_events: Vec<ThreadEvent> = results
                .into_iter()
                .map(|(result, completed_at)| ThreadEvent::ToolCompleted {
                    thread_id,
                    turn_id,
                    result,
                    timestamp: completed_at,
                })
                .collect();
            if !done_events.is_empty() {
                self.append_events_async(thread_id, done_events.clone())
                    .await?;
                history.extend(done_events);
            }
            if batch_cancelled {
                return Err(HarnessError::Cancelled);
            }

            step += 1;
        }
    }

    async fn summarize_history_for_compaction(
        &self,
        history: &[ThreadEvent],
        cancel: Option<&CancelSignal>,
    ) -> Result<String, HarnessError> {
        let transcript = render_events_for_compaction(history, 48_000);
        let req = CompletionRequest {
            model: self.model.clone(),
            system_prompt: COMPACTION_SYSTEM_PROMPT.into(),
            messages: vec![InferenceMessage::text(
                ModelRole::User,
                format!("Summarize this conversation state for continuation:\n\n{transcript}"),
            )],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            // Generous ceiling so always-reasoning models (which may ignore `enable_reasoning: false`
            // and emit thinking tokens out of the same `max_tokens` budget) never truncate the summary.
            max_tokens: Some(16_384),
            prompt_cache_key: None,
        };
        let res = if let Some(sig) = cancel {
            tokio::select! {
                biased;
                _ = sig.cancelled() => return Err(HarnessError::Cancelled),
                r = self.provider.complete(&req) => r,
            }
        } else {
            self.provider.complete(&req).await
        };
        match res {
            Ok(resp) => Ok(finalize_compaction_summary(
                Some(&resp.content),
                resp.finish_reason.as_deref(),
                history,
            )),
            Err(_) => Ok(finalize_compaction_summary(None, None, history)),
        }
    }

    async fn call_provider_cancellable(
        &self,
        req: &CompletionRequest,
        cancel: Option<&CancelSignal>,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<dive_proto::InferenceResponse, HarnessError> {
        self.call_provider_cancellable_with_prefetch(req, cancel, None, on_chunk)
            .await
    }

    async fn call_provider_cancellable_with_prefetch(
        &self,
        req: &CompletionRequest,
        cancel: Option<&CancelSignal>,
        prefetch: Option<(PrefetchedMap, &SandboxPolicy, Option<ThreadId>)>,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<dive_proto::InferenceResponse, HarnessError> {
        let on_delta = |delta: StreamDelta| match delta {
            StreamDelta::Reasoning(s) => on_chunk(TurnStreamChunk::ReasoningDelta(s)),
            StreamDelta::Content(s) => on_chunk(TurnStreamChunk::ContentDelta(s)),
            StreamDelta::ToolCallReady(call) => {
                if let Some((ref map, policy, prefetch_tid)) = prefetch {
                    let args: Value =
                        serde_json::from_str(&call.arguments_json).unwrap_or(Value::Null);
                    if let Some(tool) = self.registry.get(&call.name)
                        && tool.is_read_only_call(&args)
                        && let Ok(mut guard) = map.lock()
                        && !guard.contains_key(&call.id)
                    {
                        let sandbox = self.sandbox.clone();
                        let pol = policy.clone();
                        let cid = call.id.clone();
                        let cname = call.name.clone();
                        let handle = tokio::spawn(async move {
                            let started = Instant::now();
                            let ctx = ToolContext {
                                sandbox: sandbox.as_ref(),
                                policy: &pol,
                                thread_id: prefetch_tid,
                            };
                            let res = match tool.execute(&ctx, args).await {
                                Ok(output) => ToolResult {
                                    tool_call_id: cid,
                                    name: cname,
                                    output,
                                    is_error: false,
                                    duration_ms: Some(started.elapsed().as_millis() as u64),
                                },
                                Err(err) => ToolResult {
                                    tool_call_id: cid,
                                    name: cname,
                                    output: err,
                                    is_error: true,
                                    duration_ms: Some(started.elapsed().as_millis() as u64),
                                },
                            };
                            (res, Utc::now())
                        });
                        guard.insert(call.id, handle);
                    }
                }
            }
            StreamDelta::CacheHitTokens(_) | StreamDelta::Usage(_) => {}
        };
        if let Some(sig) = cancel {
            tokio::select! {
                biased;
                _ = sig.cancelled() => Err(HarnessError::Cancelled),
                res = self.provider.complete_stream(req, &on_delta) => res.map_err(HarnessError::Llm),
            }
        } else {
            self.provider
                .complete_stream(req, &on_delta)
                .await
                .map_err(HarnessError::Llm)
        }
    }

    async fn load_events_async(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<ThreadEvent>, HarnessError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.load_events(thread_id))
            .await
            .map_err(|e| HarnessError::StoreWorker(e.to_string()))?
            .map_err(HarnessError::Store)
    }

    async fn append_event_async(
        &self,
        thread_id: ThreadId,
        event: ThreadEvent,
    ) -> Result<(), HarnessError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.append_event(thread_id, &event))
            .await
            .map_err(|e| HarnessError::StoreWorker(e.to_string()))??;
        Ok(())
    }

    async fn append_events_async(
        &self,
        thread_id: ThreadId,
        events: Vec<ThreadEvent>,
    ) -> Result<(), HarnessError> {
        if events.is_empty() {
            return Ok(());
        }
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.append_events(thread_id, &events))
            .await
            .map_err(|e| HarnessError::StoreWorker(e.to_string()))??;
        Ok(())
    }

    /// Resolves up to 4 unique `@session:<id_or_prefix>` references found in active-window user
    /// messages into concise `<referenced_session>` transcripts from the local EventStore.
    async fn resolve_referenced_sessions_async(
        &self,
        current_thread_id: ThreadId,
        history: &[ThreadEvent],
    ) -> Vec<String> {
        let mut keys = Vec::new();
        for ev in active_event_window(history) {
            if let ThreadEvent::UserMessage { content, .. } = ev {
                for key in extract_session_refs(content) {
                    if !keys.contains(&key) {
                        keys.push(key);
                        if keys.len() >= 8 {
                            break;
                        }
                    }
                }
            }
            if keys.len() >= 8 {
                break;
            }
        }
        if keys.is_empty() {
            return Vec::new();
        }
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let threads = store.list_threads().unwrap_or_default();
            let mut resolved_ids = std::collections::HashSet::new();
            let mut blocks = Vec::new();
            for key in keys {
                let matched = threads.iter().find(|t| {
                    let full = t.id.0.to_string().to_ascii_lowercase();
                    full == key || full.starts_with(&key)
                });
                let Some(summary) = matched else {
                    blocks.push(format!(
                        "[Referenced session @session:{key} was not found in local history]"
                    ));
                    continue;
                };
                if summary.id == current_thread_id || !resolved_ids.insert(summary.id) {
                    continue;
                }
                let Ok(ref_events) = store.load_events(summary.id) else {
                    continue;
                };
                let transcript = if ref_events.is_empty() {
                    "(No messages in this session yet.)".to_string()
                } else {
                    render_events_for_compaction(&ref_events, 16_000)
                };
                blocks.push(format!(
                    "<referenced_session id=\"{}\" title=\"{}\">\n{}\n</referenced_session>",
                    summary.id.0, summary.title, transcript
                ));
            }
            blocks
        })
        .await
        .unwrap_or_default()
    }

    /// Mixed-batch parallel tool scheduler:
    /// - Partitions calls into consecutive read-only runs, consecutive disjoint-path file writes
    ///   (`write_file` / `edit_file` targeting distinct files), and sequential barriers.
    /// - Decouples sequential host authorization from parallel execution.
    /// - Deduplicates identical read-only calls within the same parallel read run.
    /// - Bounds concurrency with a Semaphore, streams `ToolCompleted` chunks as each call finishes,
    ///   converts task panics into `is_error` results, and preserves completed results on cancellation.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn execute_tool_batch(
        &self,
        calls: &[ToolCall],
        policy: &SandboxPolicy,
        authorizer: Option<&dyn ToolAuthorizer>,
        cancel: Option<&CancelSignal>,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> (Vec<PrefetchedResult>, bool) {
        self.execute_tool_batch_with_prefetch(
            None, calls, policy, authorizer, cancel, None, on_chunk,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_batch_with_prefetch(
        &self,
        thread_id: Option<ThreadId>,
        calls: &[ToolCall],
        policy: &SandboxPolicy,
        authorizer: Option<&dyn ToolAuthorizer>,
        cancel: Option<&CancelSignal>,
        prefetched: Option<&PrefetchedMap>,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> (Vec<PrefetchedResult>, bool) {
        let parsed: Vec<ParsedCall> = calls
            .iter()
            .map(|c| {
                let args: Value = serde_json::from_str(&c.arguments_json).unwrap_or(Value::Null);
                let tool = self.registry.get(&c.name);
                let is_read_only = tool.as_ref().is_some_and(|t| t.is_read_only_call(&args));
                let can_parallel_batch = tool
                    .as_ref()
                    .is_some_and(|t| t.supports_parallel_batch(&args));
                let disjoint_write_target = if !can_parallel_batch
                    && tool.is_some()
                    && matches!(c.name.as_str(), "write_file" | "edit_file")
                {
                    args["path"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .and_then(|p| policy.resolve_contained_path(std::path::Path::new(p)).ok())
                } else {
                    None
                };
                ParsedCall {
                    tool,
                    args,
                    is_read_only,
                    can_parallel_batch,
                    disjoint_write_target,
                }
            })
            .collect();

        let mut results = Vec::with_capacity(calls.len());
        let mut cursor = 0usize;
        while cursor < calls.len() {
            if cancel.is_some_and(CancelSignal::is_cancelled) {
                return (results, true);
            }

            // Collect a maximal consecutive run of parallel-safe calls (read-only tools and
            // delegated `subagent` workers in either `read_only` or `workspace` mode).
            if parsed[cursor].can_parallel_batch {
                let run_start = cursor;
                while cursor < calls.len() && parsed[cursor].can_parallel_batch {
                    cursor += 1;
                }
                let run_len = cursor - run_start;
                if run_len >= 2 {
                    let all_read_only = parsed[run_start..cursor].iter().all(|p| p.is_read_only);
                    let (run_results, cancelled) = self
                        .execute_parallel_run(
                            thread_id,
                            &calls[run_start..cursor],
                            &parsed[run_start..cursor],
                            policy,
                            authorizer,
                            cancel,
                            prefetched,
                            on_chunk,
                            all_read_only,
                        )
                        .await;
                    results.extend(run_results);
                    if cancelled {
                        return (results, true);
                    }
                    continue;
                }
                // Single parallel-safe call: run directly without JoinSet overhead.
                cursor = run_start;
            } else if parsed[cursor].disjoint_write_target.is_some() {
                // Collect a maximal consecutive run of file writes/edits targeting strictly
                // disjoint paths (same-file mutations remain strictly sequential).
                let run_start = cursor;
                let mut seen_targets = std::collections::HashSet::new();
                while cursor < calls.len() {
                    let Some(ref target) = parsed[cursor].disjoint_write_target else {
                        break;
                    };
                    if !seen_targets.insert(target.clone()) {
                        break;
                    }
                    cursor += 1;
                }
                let run_len = cursor - run_start;
                if run_len >= 2 {
                    let (run_results, cancelled) = self
                        .execute_parallel_run(
                            thread_id,
                            &calls[run_start..cursor],
                            &parsed[run_start..cursor],
                            policy,
                            authorizer,
                            cancel,
                            None,
                            on_chunk,
                            false,
                        )
                        .await;
                    results.extend(run_results);
                    if cancelled {
                        return (results, true);
                    }
                    continue;
                }
                cursor = run_start;
            }

            let call = &calls[cursor];
            let entry = &parsed[cursor];
            let prefetched_handle = prefetched
                .and_then(|m| m.lock().ok())
                .and_then(|mut g| g.remove(&call.id));
            let (res, completed_at) = if let Some(handle) = prefetched_handle {
                let joined = if let Some(sig) = cancel {
                    tokio::select! {
                        biased;
                        _ = sig.cancelled() => return (results, true),
                        r = handle => r,
                    }
                } else {
                    handle.await
                };
                match joined {
                    Ok(pair) => pair,
                    Err(_) => (
                        ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            output: "tool execution failed unexpectedly (prefetched task panicked)"
                                .into(),
                            is_error: true,
                            duration_ms: None,
                        },
                        Utc::now(),
                    ),
                }
            } else {
                let res = if let Some(sig) = cancel {
                    tokio::select! {
                        biased;
                        _ = sig.cancelled() => return (results, true),
                        r = self.execute_parsed_call(thread_id, call, entry.tool.as_ref(), &entry.args, policy, authorizer) => r,
                    }
                } else {
                    self.execute_parsed_call(
                        thread_id,
                        call,
                        entry.tool.as_ref(),
                        &entry.args,
                        policy,
                        authorizer,
                    )
                    .await
                };
                (res, Utc::now())
            };
            on_chunk(TurnStreamChunk::ToolCompleted(res.clone()));
            results.push((res, completed_at));
            cursor += 1;
        }
        (results, false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_parallel_run(
        &self,
        thread_id: Option<ThreadId>,
        calls: &[ToolCall],
        parsed: &[ParsedCall],
        policy: &SandboxPolicy,
        authorizer: Option<&dyn ToolAuthorizer>,
        cancel: Option<&CancelSignal>,
        prefetched: Option<&PrefetchedMap>,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
        dedup_identical: bool,
    ) -> (Vec<PrefetchedResult>, bool) {
        let mut ordered: Vec<Option<(ToolResult, chrono::DateTime<Utc>)>> = vec![None; calls.len()];

        // Phase 1: run sequential authorization checks first (if any), decoupling auth from execution.
        let mut approved_indices = Vec::with_capacity(calls.len());
        for (idx, call) in calls.iter().enumerate() {
            if cancel.is_some_and(CancelSignal::is_cancelled) {
                return (ordered.into_iter().flatten().collect(), true);
            }
            if let Some(gate) = authorizer {
                let auth_res = if let Some(sig) = cancel {
                    tokio::select! {
                        biased;
                        _ = sig.cancelled() => return (ordered.into_iter().flatten().collect(), true),
                        r = gate.authorize(&call.name, &parsed[idx].args) => r,
                    }
                } else {
                    gate.authorize(&call.name, &parsed[idx].args).await
                };
                if let Err(reason) = auth_res {
                    let res = ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: reason,
                        is_error: true,
                        duration_ms: None,
                    };
                    let completed_at = Utc::now();
                    on_chunk(TurnStreamChunk::ToolCompleted(res.clone()));
                    ordered[idx] = Some((res, completed_at));
                    continue;
                }
            }
            approved_indices.push(idx);
        }

        // Phase 2: optionally deduplicate identical (tool_name, args_json) calls (read-only runs).
        let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
        if dedup_identical {
            let mut dedup_map: HashMap<(String, String), usize> = HashMap::new();
            for idx in approved_indices {
                let key = (
                    calls[idx].name.clone(),
                    serde_json::to_string(&parsed[idx].args)
                        .unwrap_or_else(|_| calls[idx].arguments_json.clone()),
                );
                if let Some(&group_pos) = dedup_map.get(&key) {
                    groups[group_pos].1.push(idx);
                } else {
                    let pos = groups.len();
                    dedup_map.insert(key, pos);
                    groups.push((idx, vec![idx]));
                }
            }
        } else {
            for idx in approved_indices {
                groups.push((idx, vec![idx]));
            }
        }

        // Phase 3: execute unique read-only calls concurrently with bounded Semaphore concurrency,
        // reusing any speculatively prefetched handles launched during SSE streaming.
        let sem = Arc::new(Semaphore::new(self.max_tool_concurrency.max(1)));
        let mut set = tokio::task::JoinSet::new();
        for (leader_idx, member_indices) in groups {
            let existing_handle = prefetched.and_then(|m| {
                let mut guard = m.lock().ok()?;
                let mut found = None;
                for &idx in &member_indices {
                    if let Some(h) = guard.remove(&calls[idx].id) {
                        if found.is_none() {
                            found = Some(h);
                        } else {
                            h.abort();
                        }
                    }
                }
                found
            });
            if let Some(handle) = existing_handle {
                set.spawn(async move {
                    let (outcome, duration_ms) = match handle.await {
                        Ok((res, _)) => {
                            let d = res.duration_ms;
                            if res.is_error {
                                (Err(res.output), d)
                            } else {
                                (Ok(res.output), d)
                            }
                        }
                        Err(_) => (
                            Err(
                                "tool execution failed unexpectedly (prefetched task panicked)"
                                    .into(),
                            ),
                            None,
                        ),
                    };
                    (member_indices, outcome, duration_ms)
                });
                continue;
            }
            let tool = parsed[leader_idx].tool.clone().unwrap();
            let args = parsed[leader_idx].args.clone();
            let sandbox = self.sandbox.clone();
            let pol = policy.clone();
            let sem_clone = sem.clone();
            set.spawn(async move {
                let _permit = sem_clone.acquire_owned().await;
                let started = Instant::now();
                let ctx = ToolContext {
                    sandbox: sandbox.as_ref(),
                    policy: &pol,
                    thread_id,
                };
                let outcome = tool.execute(&ctx, args).await;
                let duration_ms = Some(started.elapsed().as_millis() as u64);
                (member_indices, outcome, duration_ms)
            });
        }

        let mut cancelled = false;
        loop {
            let next = if let Some(sig) = cancel {
                tokio::select! {
                    biased;
                    _ = sig.cancelled() => {
                        set.abort_all();
                        cancelled = true;
                        break;
                    }
                    joined = set.join_next() => joined,
                }
            } else {
                set.join_next().await
            };
            let Some(joined) = next else { break };
            match joined {
                Ok((member_indices, outcome, duration_ms)) => {
                    let completed_at = Utc::now();
                    for idx in member_indices {
                        let call = &calls[idx];
                        let res = match &outcome {
                            Ok(output) => ToolResult {
                                tool_call_id: call.id.clone(),
                                name: call.name.clone(),
                                output: output.clone(),
                                is_error: false,
                                duration_ms,
                            },
                            Err(err) => ToolResult {
                                tool_call_id: call.id.clone(),
                                name: call.name.clone(),
                                output: err.clone(),
                                is_error: true,
                                duration_ms,
                            },
                        };
                        on_chunk(TurnStreamChunk::ToolCompleted(res.clone()));
                        ordered[idx] = Some((res, completed_at));
                    }
                }
                Err(join_err) if !join_err.is_cancelled() => {
                    tracing::error!(error = %join_err, "parallel tool task panicked");
                }
                Err(_) => {}
            }
        }

        // Synthesize explicit `is_error` results for any non-cancelled task that panicked.
        if !cancelled {
            for (idx, slot) in ordered.iter_mut().enumerate() {
                if slot.is_none() {
                    let call = &calls[idx];
                    let res = ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: "tool execution failed unexpectedly (task panicked)".into(),
                        is_error: true,
                        duration_ms: None,
                    };
                    let completed_at = Utc::now();
                    on_chunk(TurnStreamChunk::ToolCompleted(res.clone()));
                    *slot = Some((res, completed_at));
                }
            }
        }

        (ordered.into_iter().flatten().collect(), cancelled)
    }

    async fn execute_parsed_call(
        &self,
        thread_id: Option<ThreadId>,
        call: &ToolCall,
        tool: Option<&Arc<dyn Tool>>,
        args: &Value,
        policy: &SandboxPolicy,
        authorizer: Option<&dyn ToolAuthorizer>,
    ) -> ToolResult {
        let Some(tool) = tool else {
            return ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: format!("unknown tool: {}", call.name),
                is_error: true,
                duration_ms: None,
            };
        };

        if let Some(gate) = authorizer
            && let Err(reason) = gate.authorize(&call.name, args).await
        {
            return ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: reason,
                is_error: true,
                duration_ms: None,
            };
        }

        let started = Instant::now();
        let ctx = ToolContext {
            sandbox: self.sandbox.as_ref(),
            policy,
            thread_id,
        };
        match tool.execute(&ctx, args.clone()).await {
            Ok(output) => ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output,
                is_error: false,
                duration_ms: Some(started.elapsed().as_millis() as u64),
            },
            Err(err) => ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: err,
                is_error: true,
                duration_ms: Some(started.elapsed().as_millis() as u64),
            },
        }
    }
}

struct ParsedCall {
    tool: Option<Arc<dyn Tool>>,
    args: Value,
    is_read_only: bool,
    can_parallel_batch: bool,
    disjoint_write_target: Option<std::path::PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::InferenceResponse;
    use dive_sandbox::LocalProcessSandbox;
    use dive_store::SqliteStore;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockDeepSeek {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ModelProvider for MockDeepSeek {
        async fn complete(&self, _req: &CompletionRequest) -> Result<InferenceResponse, LlmError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(InferenceResponse {
                    model: "deepseek-reasoner".into(),
                    content: String::new(),
                    reasoning_content: Some("Need to call echo tool first.".into()),
                    reasoning_signature: None,
                    tool_calls: vec![ToolCall {
                        id: "tc_1".into(),
                        name: "echo".into(),
                        arguments_json: r#"{"text":"whale-splash"}"#.into(),
                    }],
                    prompt_cache_hit_tokens: Some(512),
                    usage: None,
                    finish_reason: None,
                })
            } else {
                Ok(InferenceResponse {
                    model: "deepseek-reasoner".into(),
                    content: "Done! Tool returned whale-splash.".into(),
                    reasoning_content: Some("Tool succeeded.".into()),
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: Some(640),
                    usage: None,
                    finish_reason: None,
                })
            }
        }
    }

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: "echo".into(),
                description: "Echo input text".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
            Ok(args["text"].as_str().unwrap_or_default().to_string())
        }
    }

    #[tokio::test]
    async fn harness_executes_tool_loop_and_persists_events() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let provider = Arc::new(MockDeepSeek {
            calls: AtomicUsize::new(0),
        });
        let sandbox = Arc::new(LocalProcessSandbox);
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));

        let engine = HarnessEngine::new(
            provider,
            sandbox,
            store.clone(),
            registry,
            "You are Dive.",
            "deepseek-reasoner",
        );

        let tid = ThreadId::new();
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp"));
        let answer = engine
            .run_turn(tid, WhaleId("11".repeat(32)), "Say hi", &policy)
            .await
            .unwrap();

        assert_eq!(answer, "Done! Tool returned whale-splash.");
        let events = store.load_events(tid).unwrap();
        assert_eq!(events.len(), 4); // UserMessage, ToolInvoked, ToolCompleted, AssistantMessage
    }

    #[tokio::test]
    async fn builtin_tools_write_read_list_and_block_worktree_escape() {
        let dir = std::env::temp_dir().join(format!("dive-harness-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            sandbox: &sandbox,
            policy: &policy,
            thread_id: None,
        };

        let mut registry = ToolRegistry::new();
        register_default_tools(&mut registry);

        // Write a file inside worktree.
        let write = registry.get("write_file").unwrap();
        let res = write
            .execute(
                &ctx,
                serde_json::json!({"path": "src/whale.txt", "content": "line1\nline2\nline3\n"}),
            )
            .await
            .unwrap();
        assert!(res.contains("wrote"));

        // Read specific line range back.
        let read = registry.get("read_file").unwrap();
        let content = read
            .execute(
                &ctx,
                serde_json::json!({"path": "src/whale.txt", "start_line": 2, "end_line": 2}),
            )
            .await
            .unwrap();
        assert_eq!(content, "2: line2");

        // List directory.
        let list = registry.get("list_dir").unwrap();
        let entries = list
            .execute(&ctx, serde_json::json!({"path": "src"}))
            .await
            .unwrap();
        assert_eq!(entries, "whale.txt");

        // Attempt path escape MUST fail.
        let escaped = read
            .execute(&ctx, serde_json::json!({"path": "../../../etc/passwd"}))
            .await;
        assert!(escaped.is_err());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn harness_persists_and_forwards_user_images_to_provider() {
        struct VisionCheckProvider {
            saw_image: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl ModelProvider for VisionCheckProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<InferenceResponse, LlmError> {
                if let Some(first) = req.messages.first()
                    && first.images.len() == 1
                    && first.images[0].media_type == "image/png"
                    && first.images[0].data_base64 == "iVBORw0KGgo="
                {
                    self.saw_image.store(true, Ordering::SeqCst);
                }
                Ok(InferenceResponse {
                    model: "vision-test".into(),
                    content: "I see your PNG screenshot.".into(),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                    usage: None,
                    finish_reason: None,
                })
            }
        }

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let provider = Arc::new(VisionCheckProvider {
            saw_image: std::sync::atomic::AtomicBool::new(false),
        });
        let engine = HarnessEngine::new(
            provider.clone(),
            Arc::new(LocalProcessSandbox),
            store.clone(),
            ToolRegistry::new(),
            "You are Dive.",
            "vision-test",
        );

        let tid = ThreadId::new();
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp"));
        let answer = engine
            .run_turn_with_images(
                tid,
                WhaleId("22".repeat(32)),
                "What is in this image?",
                vec![ImageAttachment {
                    media_type: "image/png".into(),
                    data_base64: "iVBORw0KGgo=".into(),
                    filename: Some("ui.png".into()),
                }],
                &policy,
            )
            .await
            .unwrap();

        assert_eq!(answer, "I see your PNG screenshot.");
        assert!(provider.saw_image.load(Ordering::SeqCst));

        let events = store.load_events(tid).unwrap();
        match &events[0] {
            ThreadEvent::UserMessage { images, .. } => {
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].filename.as_deref(), Some("ui.png"));
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }

    #[test]
    fn repairs_orphan_tool_invoked_prunes_old_images_and_compacts_history() {
        let tid = ThreadId::new();
        let t1 = TurnId::new();
        let t2 = TurnId::new();
        let t3 = TurnId::new();
        let whale = WhaleId("33".repeat(32));
        let img = ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
            filename: Some("old.png".into()),
        };

        let events = vec![
            ThreadEvent::UserMessage {
                thread_id: tid,
                turn_id: t1,
                author: whale.clone(),
                content: "turn 1".into(),
                images: vec![img],
                files: vec![],
                timestamp: Utc::now(),
            },
            // Orphaned ToolInvoked with NO ToolCompleted before turn 2!
            ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: t1,
                call: ToolCall {
                    id: "orphan_1".into(),
                    name: "run_command".into(),
                    arguments_json: "{}".into(),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: Utc::now(),
            },
            ThreadEvent::UserMessage {
                thread_id: tid,
                turn_id: t2,
                author: whale.clone(),
                content: "turn 2".into(),
                images: vec![],
                files: vec![],
                timestamp: Utc::now(),
            },
            ThreadEvent::AssistantMessage {
                thread_id: tid,
                turn_id: t2,
                content: "a".repeat(2000),
                reasoning_summary: None,
                usage: None,
                timestamp: Utc::now(),
            },
            ThreadEvent::UserMessage {
                thread_id: tid,
                turn_id: t3,
                author: whale,
                content: "turn 3".into(),
                images: vec![],
                files: vec![],
                timestamp: Utc::now(),
            },
        ];

        // 1. Orphan tool call must have a synthesized Tool result right after it, and turn 1 image stripped.
        let msgs = events_to_messages(&events, t3, 100_000);
        assert!(msgs[0].images.is_empty());
        assert!(msgs[0].content.contains("attached 1 earlier image"));
        assert_eq!(msgs[1].role, ModelRole::Assistant);
        assert_eq!(msgs[2].role, ModelRole::Tool);
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("orphan_1"));

        // 2. Tight budget compacts turns cleanly using System marker (never fake User) and satisfies budget.
        let compact = events_to_messages(&events, t3, 200);
        assert!(estimate_messages_tokens(&compact) <= 200);
        assert!(
            compact.iter().any(|m| m.role == ModelRole::System
                && m.content.contains("omitted to fit context window"))
        );
        assert_eq!(compact.last().unwrap().content, "turn 3");
    }

    #[test]
    fn enforces_intra_turn_budget_invariant_and_dedups_superseded_reads() {
        let tid = ThreadId::new();
        let t1 = TurnId::new();
        let whale = WhaleId("44".repeat(32));

        // Simulate a single massive agentic turn with 8 verbose tool calls including superseded reads.
        let mut events = vec![ThreadEvent::UserMessage {
            thread_id: tid,
            turn_id: t1,
            author: whale,
            content: "Refactor lib.rs and run tests".into(),
            images: vec![],
            files: vec![],
            timestamp: Utc::now(),
        }];

        // Step 1: read_file on src/lib.rs (will be invalidated by edit_file in step 2)
        events.push(ThreadEvent::ToolInvoked {
            thread_id: tid,
            turn_id: t1,
            call: ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments_json: r#"{"path":"src/lib.rs"}"#.into(),
            },
            brief: None,
            reasoning_content: None,
            reasoning_signature: None,
            usage: None,
            timestamp: Utc::now(),
        });
        events.push(ThreadEvent::ToolCompleted {
            thread_id: tid,
            turn_id: t1,
            result: ToolResult {
                tool_call_id: "c1".into(),
                name: "read_file".into(),
                output: "old_file_body\n".repeat(400),
                is_error: false,
                duration_ms: None,
            },
            timestamp: Utc::now(),
        });

        // Step 2: edit_file on src/lib.rs
        events.push(ThreadEvent::ToolInvoked {
            thread_id: tid,
            turn_id: t1,
            call: ToolCall {
                id: "c2".into(),
                name: "edit_file".into(),
                arguments_json: r#"{"path":"src/lib.rs","old_string":"a","new_string":"b"}"#.into(),
            },
            brief: None,
            reasoning_content: None,
            reasoning_signature: None,
            usage: None,
            timestamp: Utc::now(),
        });
        events.push(ThreadEvent::ToolCompleted {
            thread_id: tid,
            turn_id: t1,
            result: ToolResult {
                tool_call_id: "c2".into(),
                name: "edit_file".into(),
                output: "replaced 1 occurrence in src/lib.rs".into(),
                is_error: false,
                duration_ms: None,
            },
            timestamp: Utc::now(),
        });

        // Steps 3..8: heavy run_command outputs inside the SAME single turn
        for i in 3..=8 {
            let id = format!("c{i}");
            events.push(ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: t1,
                call: ToolCall {
                    id: id.clone(),
                    name: "run_command".into(),
                    arguments_json: format!(r#"{{"command":"cargo test {i}"}}"#),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: Utc::now(),
            });
            events.push(ThreadEvent::ToolCompleted {
                thread_id: tid,
                turn_id: t1,
                result: ToolResult {
                    tool_call_id: id,
                    name: "run_command".into(),
                    output: format!(
                        "HEAD_{i}\n{}\nTAIL_EXIT_ERROR_{i}",
                        "log_line\n".repeat(300)
                    ),
                    is_error: i == 8,
                    duration_ms: None,
                },
                timestamp: Utc::now(),
            });
        }

        // With a moderate budget, Pass 1 must invalidate stale read_file and Pass 2 must compact
        // earlier tool outputs inside the single turn while preserving the tail error.
        let budgeted = events_to_messages(&events, t1, 2_500);
        assert!(estimate_messages_tokens(&budgeted) <= 2_500);
        let c1_msg = budgeted
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("c1"))
            .unwrap();
        assert!(c1_msg.content.contains("superseded"));
        let c8_msg = budgeted
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("c8"))
            .unwrap();
        assert!(c8_msg.is_error);
        assert!(c8_msg.content.contains("TAIL_EXIT_ERROR_8"));

        // Even under an extreme tiny budget on a single turn, the hard invariant MUST hold and
        // every remaining Tool message must still match an Assistant tool_call.
        let tiny = events_to_messages(&events, t1, 300);
        assert!(estimate_messages_tokens(&tiny) <= 300);
        let call_ids: std::collections::HashSet<&str> = tiny
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|c| c.id.as_str()))
            .collect();
        for m in &tiny {
            if m.role == ModelRole::Tool {
                assert!(call_ids.contains(m.tool_call_id.as_deref().unwrap()));
            }
        }
    }

    #[tokio::test]
    async fn persists_compacted_checkpoint_and_replays_from_it() {
        struct CompactProvider {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl ModelProvider for CompactProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<InferenceResponse, LlmError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if req.system_prompt.contains("compacting an ongoing") {
                    return Ok(InferenceResponse {
                        model: "test-small".into(),
                        content: "**Goal**: Finish refactor.\n**Files Modified**: src/lib.rs"
                            .into(),
                        reasoning_content: None,
                        reasoning_signature: None,
                        tool_calls: vec![],
                        prompt_cache_hit_tokens: None,
                        usage: None,
                        finish_reason: None,
                    });
                }
                // Verify the post-compaction request starts from the System checkpoint summary
                // instead of replaying the massive old turn verbatim.
                if n >= 2 {
                    assert!(req.messages.iter().any(|m| m.role == ModelRole::System
                        && m.content.contains("Compacted conversation summary")));
                }
                Ok(InferenceResponse {
                    model: "test-small".into(),
                    content: "ok".into(),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                    usage: None,
                    finish_reason: None,
                })
            }
        }

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let tid = ThreadId::new();
        let t_old = TurnId::new();
        let whale = WhaleId("55".repeat(32));
        // Seed a large prior turn that exceeds 82% of our 2048-token test context window.
        store
            .append_event(
                tid,
                &ThreadEvent::UserMessage {
                    thread_id: tid,
                    turn_id: t_old,
                    author: whale.clone(),
                    content: "Large prior context ".repeat(400),
                    images: vec![],
                    files: vec![],
                    timestamp: Utc::now(),
                },
            )
            .unwrap();
        store
            .append_event(
                tid,
                &ThreadEvent::AssistantMessage {
                    thread_id: tid,
                    turn_id: t_old,
                    content: "Large prior answer ".repeat(400),
                    reasoning_summary: None,
                    usage: None,
                    timestamp: Utc::now(),
                },
            )
            .unwrap();

        let provider = Arc::new(CompactProvider {
            calls: AtomicUsize::new(0),
        });
        let engine = HarnessEngine::new(
            provider,
            Arc::new(LocalProcessSandbox),
            store.clone(),
            ToolRegistry::new(),
            "You are Dive.",
            "test-small",
        )
        .with_context_window(Some(2048));

        let ans = engine
            .run_turn(
                tid,
                whale,
                "Continue please",
                &SandboxPolicy::strict(PathBuf::from("/tmp")),
            )
            .await
            .unwrap();
        assert_eq!(ans, "ok");

        let persisted = store.load_events(tid).unwrap();
        assert!(
            persisted
                .iter()
                .any(|e| matches!(e, ThreadEvent::Compacted { .. }))
        );
    }

    #[tokio::test]
    async fn edit_file_replaces_unique_target_and_rejects_ambiguous() {
        let dir = std::env::temp_dir().join(format!("dive-edit-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("a.rs"), "let x = 1;\nlet y = 1;\n")
            .await
            .unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            sandbox: &sandbox,
            policy: &policy,
            thread_id: None,
        };
        let tool = EditFileTool;

        // Ambiguous without replace_all -> error
        let err = tool
            .execute(
                &ctx,
                serde_json::json!({"path":"a.rs","old_string":"1","new_string":"2"}),
            )
            .await;
        assert!(err.is_err());

        // Unique replacement succeeds
        tool.execute(
            &ctx,
            serde_json::json!({"path":"a.rs","old_string":"let x = 1;","new_string":"let x = 42;"}),
        )
        .await
        .unwrap();
        let after = tokio::fs::read_to_string(dir.join("a.rs")).await.unwrap();
        assert_eq!(after, "let x = 42;\nlet y = 1;\n");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn executes_mixed_read_write_batches_in_parallel_with_dedup_auth_and_panic_safety() {
        use std::sync::Mutex;

        struct SlowReadTool {
            in_flight: Arc<AtomicUsize>,
            max_in_flight: Arc<AtomicUsize>,
            exec_count: Arc<AtomicUsize>,
            log: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl Tool for SlowReadTool {
            fn is_read_only(&self) -> bool {
                true
            }
            fn schema(&self) -> ToolSchema {
                ToolSchema {
                    name: "slow_read".into(),
                    description: "Slow read-only test tool".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }
            async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
                let key = args["key"].as_str().unwrap_or_default().to_string();
                if key == "panic_now" {
                    panic!("simulated tool panic");
                }
                self.exec_count.fetch_add(1, Ordering::SeqCst);
                let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(70)).await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                self.log.lock().unwrap().push(format!("read:{key}"));
                Ok(format!("val:{key}"))
            }
        }

        struct MutateTool {
            log: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl Tool for MutateTool {
            fn schema(&self) -> ToolSchema {
                ToolSchema {
                    name: "mutate".into(),
                    description: "Mutating barrier tool".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }
            async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
                let key = args["key"].as_str().unwrap_or_default().to_string();
                self.log.lock().unwrap().push(format!("mutate:{key}"));
                Ok(format!("mutated:{key}"))
            }
        }

        struct AllowAllAuth(AtomicUsize);

        #[async_trait]
        impl ToolAuthorizer for AllowAllAuth {
            async fn authorize(&self, _tool_name: &str, _args: &Value) -> Result<(), String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let exec_count = Arc::new(AtomicUsize::new(0));
        let log = Arc::new(Mutex::new(Vec::new()));

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(SlowReadTool {
            in_flight,
            max_in_flight: max_in_flight.clone(),
            exec_count: exec_count.clone(),
            log: log.clone(),
        }));
        registry.register(Arc::new(MutateTool { log: log.clone() }));

        let engine = HarnessEngine::new(
            Arc::new(MockDeepSeek {
                calls: AtomicUsize::new(0),
            }),
            Arc::new(LocalProcessSandbox),
            Arc::new(SqliteStore::open_in_memory().unwrap()),
            registry,
            "You are Dive.",
            "deepseek-reasoner",
        );

        let calls = vec![
            ToolCall {
                id: "1".into(),
                name: "slow_read".into(),
                arguments_json: r#"{"key":"a"}"#.into(),
            },
            // Duplicate of call 1 in the same parallel run -> should execute only once!
            ToolCall {
                id: "2".into(),
                name: "slow_read".into(),
                arguments_json: r#"{"key":"a"}"#.into(),
            },
            ToolCall {
                id: "3".into(),
                name: "slow_read".into(),
                arguments_json: r#"{"key":"b"}"#.into(),
            },
            // Mutating barrier MUST wait for 1..3 and run before 5..7.
            ToolCall {
                id: "4".into(),
                name: "mutate".into(),
                arguments_json: r#"{"key":"m1"}"#.into(),
            },
            ToolCall {
                id: "5".into(),
                name: "slow_read".into(),
                arguments_json: r#"{"key":"c"}"#.into(),
            },
            ToolCall {
                id: "6".into(),
                name: "slow_read".into(),
                arguments_json: r#"{"key":"panic_now"}"#.into(),
            },
        ];

        let auth = AllowAllAuth(AtomicUsize::new(0));
        let streamed_done = Arc::new(AtomicUsize::new(0));
        let streamed_done_cb = streamed_done.clone();
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp"));

        let (results_with_ts, cancelled) = engine
            .execute_tool_batch(&calls, &policy, Some(&auth), None, &move |chunk| {
                if matches!(chunk, TurnStreamChunk::ToolCompleted(_)) {
                    streamed_done_cb.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await;
        let results: Vec<ToolResult> = results_with_ts.into_iter().map(|(r, _)| r).collect();

        assert!(!cancelled);
        assert_eq!(auth.0.load(Ordering::SeqCst), 6);
        assert_eq!(streamed_done.load(Ordering::SeqCst), 6);
        // Must have observed genuine concurrency even with ToolAuthorizer present!
        assert!(max_in_flight.load(Ordering::SeqCst) >= 2);
        // Deduplicated `a` ran once + `b` + `c` = 3 non-panicking executions (not 4).
        assert_eq!(exec_count.load(Ordering::SeqCst), 3);

        // Results preserved in exact original call order, and panicking task turned into is_error.
        let ids: Vec<&str> = results.iter().map(|r| r.tool_call_id.as_str()).collect();
        assert_eq!(ids, vec!["1", "2", "3", "4", "5", "6"]);
        assert_eq!(results[0].output, "val:a");
        assert_eq!(results[1].output, "val:a");
        assert_eq!(results[3].output, "mutated:m1");
        assert!(results[5].is_error);
        assert!(results[5].output.contains("panicked"));

        // Ordering invariant: `mutate:m1` happened strictly after `a`/`b` and before `c`.
        let trace = log.lock().unwrap();
        let m_pos = trace.iter().position(|s| s == "mutate:m1").unwrap();
        let c_pos = trace.iter().position(|s| s == "read:c").unwrap();
        assert_eq!(m_pos, 2);
        assert!(c_pos > m_pos);
    }

    #[tokio::test]
    async fn resolves_at_session_references_into_llm_context() {
        struct RefCaptureProvider {
            saw_ref: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl ModelProvider for RefCaptureProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<InferenceResponse, LlmError> {
                let found = req.messages.iter().any(|m| {
                    m.role == ModelRole::System
                        && m.content.contains("<referenced_session")
                        && m.content.contains("Secret root cause: mutex deadlock")
                });
                if found {
                    self.saw_ref.store(true, Ordering::SeqCst);
                }
                Ok(InferenceResponse {
                    model: "test-model".into(),
                    content: "Reviewed referenced session.".into(),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                    usage: None,
                    finish_reason: None,
                })
            }
        }

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let ref_tid = ThreadId::new();
        let now = Utc::now();
        store
            .upsert_thread(&dive_proto::ThreadSummary {
                id: ref_tid,
                title: "Deadlock Investigation".into(),
                worktree: None,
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
            })
            .unwrap();
        store
            .append_event(
                ref_tid,
                &ThreadEvent::AssistantMessage {
                    thread_id: ref_tid,
                    turn_id: TurnId::new(),
                    content: "Secret root cause: mutex deadlock in pool.rs".into(),
                    reasoning_summary: None,
                    usage: None,
                    timestamp: now,
                },
            )
            .unwrap();

        let provider = Arc::new(RefCaptureProvider {
            saw_ref: std::sync::atomic::AtomicBool::new(false),
        });
        let engine = HarnessEngine::new(
            provider.clone(),
            Arc::new(LocalProcessSandbox),
            store.clone(),
            ToolRegistry::new(),
            "You are Dive.",
            "test-model",
        );

        let short_id = &ref_tid.0.to_string()[..8];
        let cur_tid = ThreadId::new();
        let ans = engine
            .run_turn(
                cur_tid,
                WhaleId("66".repeat(32)),
                format!("请帮我复核一下 @session:{short_id} 的结论"),
                &SandboxPolicy::strict(PathBuf::from("/tmp")),
            )
            .await
            .unwrap();
        assert_eq!(ans, "Reviewed referenced session.");
        assert!(provider.saw_ref.load(Ordering::SeqCst));
    }

    #[test]
    fn hard_budget_drops_oldest_steps_first_and_preserves_newest_tool_output() {
        assert_eq!(model_context_window("gpt-4.1"), 1_000_000);
        assert_eq!(model_context_window("gemini-2.5-pro"), 1_000_000);

        let tid = ThreadId::new();
        let t1 = TurnId::new();
        let whale = WhaleId("77".repeat(32));
        let mut events = vec![ThreadEvent::UserMessage {
            thread_id: tid,
            turn_id: t1,
            author: whale,
            content: "Refactor HTTP router".into(),
            images: vec![],
            files: vec![],
            timestamp: Utc::now(),
        }];

        // 10 older giant write_file steps (heavy assistant arguments)
        for i in 0..10 {
            let id = format!("w{i}");
            events.push(ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: t1,
                call: ToolCall {
                    id: id.clone(),
                    name: "write_file".into(),
                    arguments_json: format!(
                        r#"{{"path":"src/mod_{i}.rs","content":"{}"}}"#,
                        "fn f() {}\n".repeat(120)
                    ),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: Utc::now(),
            });
            events.push(ThreadEvent::ToolCompleted {
                thread_id: tid,
                turn_id: t1,
                result: ToolResult {
                    tool_call_id: id,
                    name: "write_file".into(),
                    output: format!("wrote 1200 bytes to src/mod_{i}.rs"),
                    is_error: false,
                    duration_ms: None,
                },
                timestamp: Utc::now(),
            });
        }

        // Brand-new read_file step at the tail (~1200 chars): MUST stay verbatim!
        let fresh_body = (1..=30)
            .map(|n| format!("{n}: important_signal_line_{n}_content_here"))
            .collect::<Vec<_>>()
            .join("\n");
        events.push(ThreadEvent::ToolInvoked {
            thread_id: tid,
            turn_id: t1,
            call: ToolCall {
                id: "fresh_read".into(),
                name: "read_file".into(),
                arguments_json: r#"{"path":"src/handler.rs"}"#.into(),
            },
            brief: None,
            reasoning_content: None,
            reasoning_signature: None,
            usage: None,
            timestamp: Utc::now(),
        });
        events.push(ThreadEvent::ToolCompleted {
            thread_id: tid,
            turn_id: t1,
            result: ToolResult {
                tool_call_id: "fresh_read".into(),
                name: "read_file".into(),
                output: fresh_body.clone(),
                is_error: false,
                duration_ms: None,
            },
            timestamp: Utc::now(),
        });

        // Budget forces dropping old write_file steps, but leaves plenty of room for the fresh read.
        let budgeted = events_to_messages(&events, t1, 1_500);
        assert!(estimate_messages_tokens(&budgeted) <= 1_500);
        let fresh_msg = budgeted
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("fresh_read"))
            .expect("newest tool output must remain present");
        assert_eq!(fresh_msg.content, fresh_body);
    }

    #[test]
    fn mid_turn_compacted_window_inserts_user_continuation_anchor() {
        let tid = ThreadId::new();
        let t1 = TurnId::new();
        let events = vec![ThreadEvent::Compacted {
            thread_id: tid,
            turn_id: t1,
            summary: "Router compiles; next step is auth middleware.".into(),
            compacted_events: 42,
            estimated_tokens_before: 800_000,
            estimated_tokens_after: 200,
            timestamp: Utc::now(),
        }];
        let msgs = events_to_messages(&events, t1, 100_000);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, ModelRole::System);
        assert_eq!(msgs[1].role, ModelRole::User);
    }

    #[tokio::test]
    async fn parallelizes_disjoint_file_writes_while_serializing_same_file_edits() {
        let dir = std::env::temp_dir().join(format!("dive-par-write-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let provider = Arc::new(MockDeepSeek {
            calls: AtomicUsize::new(0),
        });
        let mut registry = ToolRegistry::new();
        register_default_tools(&mut registry);

        let engine = HarnessEngine::new(
            provider,
            Arc::new(LocalProcessSandbox),
            store,
            registry,
            "You are Dive.",
            "deepseek-reasoner",
        );
        let policy = SandboxPolicy::strict(dir.clone());

        // Batch: 2 disjoint writes (a.txt, b.txt) followed by 2 sequential edits to a.txt.
        let calls = vec![
            ToolCall {
                id: "w1".into(),
                name: "write_file".into(),
                arguments_json: r#"{"path":"a.txt","content":"step0"}"#.into(),
            },
            ToolCall {
                id: "w2".into(),
                name: "write_file".into(),
                arguments_json: r#"{"path":"b.txt","content":"file_b"}"#.into(),
            },
            ToolCall {
                id: "e1".into(),
                name: "edit_file".into(),
                arguments_json: r#"{"path":"a.txt","old_string":"step0","new_string":"step1"}"#
                    .into(),
            },
            ToolCall {
                id: "e2".into(),
                name: "edit_file".into(),
                arguments_json: r#"{"path":"a.txt","old_string":"step1","new_string":"step2"}"#
                    .into(),
            },
        ];

        let (results_with_ts, cancelled) = engine
            .execute_tool_batch(&calls, &policy, None, None, &|_| {})
            .await;
        let results: Vec<ToolResult> = results_with_ts.into_iter().map(|(r, _)| r).collect();
        assert!(!cancelled);
        assert_eq!(results.len(), 4);
        assert!(results.iter().all(|r| !r.is_error), "results={results:?}");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "step2");
        assert_eq!(
            std::fs::read_to_string(dir.join("b.txt")).unwrap(),
            "file_b"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_edit_applies_atomically_and_rolls_back_on_error() {
        let dir = std::env::temp_dir().join(format!("dive-multi-edit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.rs"),
            "fn alpha() -> i32 { 1 }\nfn beta() -> i32 { 2 }\n",
        )
        .unwrap();
        std::fs::write(dir.join("b.rs"), "const VALUE: i32 = 10;\n").unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            sandbox: &sandbox,
            policy: &policy,
            thread_id: None,
        };
        let tool = MultiEditTool;

        // 1. Failing second edit must NOT modify a.rs (strict atomicity).
        let err = tool
            .execute(
                &ctx,
                serde_json::json!({
                    "edits": [
                        { "path": "a.rs", "old_string": "1", "new_string": "100" },
                        { "path": "b.rs", "old_string": "DOES_NOT_EXIST", "new_string": "200" }
                    ]
                }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("0 files modified"), "unexpected err: {err}");
        assert!(
            std::fs::read_to_string(dir.join("a.rs"))
                .unwrap()
                .contains("{ 1 }")
        );

        // 2. Valid multi-hunk + multi-file edits succeed together.
        let ok = tool
            .execute(
                &ctx,
                serde_json::json!({
                    "edits": [
                        { "path": "a.rs", "old_string": "{ 1 }", "new_string": "{ 10 }" },
                        { "path": "a.rs", "old_string": "{ 2 }", "new_string": "{ 20 }" },
                        { "path": "b.rs", "old_string": "10;", "new_string": "42;" }
                    ]
                }),
            )
            .await
            .unwrap();
        assert!(ok.contains("3 replacement(s) across 2 file(s)"), "ok={ok}");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.rs")).unwrap(),
            "fn alpha() -> i32 { 10 }\nfn beta() -> i32 { 20 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("b.rs")).unwrap(),
            "const VALUE: i32 = 42;\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mid_turn_compaction_respects_soft_cap_on_large_context_models() {
        let tid = ThreadId::new();
        let t1 = TurnId::new();
        let mut events = vec![ThreadEvent::UserMessage {
            thread_id: tid,
            turn_id: t1,
            author: WhaleId("u".into()),
            content: "Refactor router".into(),
            images: vec![],
            files: vec![],
            timestamp: Utc::now(),
        }];
        // Push 10 steps (~400 tokens each -> ~4k tokens total)
        let body = "x".repeat(1600);
        for i in 0..10 {
            events.push(ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: t1,
                call: ToolCall {
                    id: format!("c{i}"),
                    name: "run_command".into(),
                    arguments_json: r#"{"command":"echo hi"}"#.into(),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: Utc::now(),
            });
            events.push(ThreadEvent::ToolCompleted {
                thread_id: tid,
                turn_id: t1,
                result: ToolResult {
                    tool_call_id: format!("c{i}"),
                    name: "run_command".into(),
                    output: body.clone(),
                    is_error: false,
                    duration_ms: None,
                },
                timestamp: Utc::now(),
            });
        }
        // Without soft cap on a 900K budget, ~4K tokens does not trigger compaction.
        assert!(
            should_persist_mid_turn_compaction(&events, t1, 900_000, None, COMPACTION_TRIGGER_PCT)
                .is_none()
        );
        // With a 3_000-token soft cap, mid-turn compaction triggers early.
        assert!(
            should_persist_mid_turn_compaction(
                &events,
                t1,
                900_000,
                Some(3_000),
                COMPACTION_TRIGGER_PCT
            )
            .is_some()
        );
    }

    #[tokio::test]
    async fn subagent_executes_isolated_read_only_task_and_supports_parallel_batch() {
        struct QuickAnswerProvider;

        #[async_trait]
        impl ModelProvider for QuickAnswerProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<dive_proto::InferenceResponse, LlmError> {
                let user_msg = req
                    .messages
                    .iter()
                    .find(|m| m.role == ModelRole::User)
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                // Verify recursion guard: child registry must not expose `subagent`.
                assert!(!req.tools.contains_key("subagent"));
                assert!(req.tools.contains_key("read_file"));
                assert!(!req.tools.contains_key("write_file"));
                Ok(dive_proto::InferenceResponse {
                    model: req.model.clone(),
                    content: format!("summary for: {user_msg}"),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                    usage: Some(dive_proto::TokenUsage {
                        prompt_tokens: 100,
                        completion_tokens: 25,
                        cache_hit_tokens: 0,
                        duration_ms: 10,
                    }),
                    finish_reason: None,
                })
            }
        }

        let dir = std::env::temp_dir().join(format!("dive-subagent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let provider: Arc<dyn ModelProvider> = Arc::new(QuickAnswerProvider);
        let sandbox: Arc<dyn SandboxRunner> = Arc::new(LocalProcessSandbox);
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let mut registry = ToolRegistry::new();
        register_default_tools(&mut registry);
        let sub_reg = register_subagent_tool(
            &mut registry,
            provider.clone(),
            sandbox.clone(),
            "deepseek-reasoner",
            ReasoningEffort::Medium,
        );
        sub_reg.set_parent_store(store.clone());
        let observed = Arc::new(std::sync::Mutex::new(
            Vec::<dive_proto::SubagentActivity>::new(),
        ));
        let obs_cb = observed.clone();
        sub_reg.set_observer(Arc::new(move |act| {
            obs_cb.lock().unwrap().push(act);
        }));

        let engine = HarnessEngine::new(
            provider,
            sandbox,
            store.clone(),
            registry,
            "You are Dive.",
            "deepseek-reasoner",
        );
        let policy = SandboxPolicy::strict(dir.clone());

        let calls = vec![
            ToolCall {
                id: "s1".into(),
                name: "subagent".into(),
                arguments_json: r#"{"task":"inspect router handlers","mode":"read_only"}"#.into(),
            },
            ToolCall {
                id: "s2".into(),
                name: "subagent".into(),
                arguments_json: r#"{"task":"inspect auth middleware","mode":"read_only"}"#.into(),
            },
        ];

        let (results_with_ts, cancelled) = engine
            .execute_tool_batch(&calls, &policy, None, None, &|_| {})
            .await;
        let results: Vec<ToolResult> = results_with_ts.into_iter().map(|(r, _)| r).collect();
        assert!(!cancelled);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| !r.is_error), "results={results:?}");
        assert!(
            results[0]
                .output
                .contains("summary for: inspect router handlers")
        );
        assert!(
            results[1]
                .output
                .contains("summary for: inspect auth middleware")
        );
        // Background subagent launch returns immediately and can be collected via `subagent_output`.
        let bg_launch = vec![ToolCall {
            id: "s-bg".into(),
            name: "subagent".into(),
            arguments_json:
                r#"{"task":"inspect schema spec","mode":"read_only","run_in_background":true}"#
                    .into(),
        }];
        let (bg_res, bg_cancelled) = engine
            .execute_tool_batch(&bg_launch, &policy, None, None, &|_| {})
            .await;
        assert!(!bg_cancelled);
        assert!(!bg_res[0].0.is_error);
        assert!(bg_res[0].0.output.contains("sub-3"));

        let wait_calls = vec![
            ToolCall {
                id: "s-wait".into(),
                name: "subagent_output".into(),
                arguments_json: r#"{"subagent_id":"sub-3","wait_secs":10}"#.into(),
            },
            ToolCall {
                id: "s-list".into(),
                name: "subagent_output".into(),
                arguments_json: r#"{}"#.into(),
            },
        ];
        let (wait_res, wait_cancelled) = engine
            .execute_tool_batch(&wait_calls, &policy, None, None, &|_| {})
            .await;
        assert!(!wait_cancelled);
        assert!(!wait_res[0].0.is_error, "wait={:?}", wait_res[0].0);
        assert!(
            wait_res[0]
                .0
                .output
                .contains("summary for: inspect schema spec")
        );
        assert!(wait_res[1].0.output.contains("sub-3"));

        // Parent top-level threads table must remain completely untouched, while child transcripts
        // are persisted under their own child_thread_id and live observer received lifecycle snapshots.
        assert!(store.list_threads().unwrap().is_empty());
        let snaps = observed.lock().unwrap();
        assert!(
            snaps.iter().any(|s| s.subagent_id == "sub-3"
                && s.status == dive_proto::SubagentRunStatus::Completed)
        );
        let sub3_cid = snaps
            .iter()
            .find(|s| s.subagent_id == "sub-3")
            .unwrap()
            .child_thread_id;
        assert!(!store.load_events(sub3_cid).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doom_loop_tracker_nudges_after_three_identical_failures_and_resets_on_edit() {
        let mut tracker = DoomLoopTracker::default();
        let call = ToolCall {
            id: "c1".into(),
            name: "run_command".into(),
            arguments_json: r#"{"command":"cargo build"}"#.into(),
        };
        let err_res = ToolResult {
            tool_call_id: "c1".into(),
            name: "run_command".into(),
            output: "error[E0425]: cannot find value `foo`".into(),
            is_error: true,
            duration_ms: None,
        };

        let now = Utc::now();
        let err_pair = (err_res, now);
        assert!(
            tracker
                .observe(std::slice::from_ref(&call), std::slice::from_ref(&err_pair))
                .is_none()
        );
        assert!(
            tracker
                .observe(std::slice::from_ref(&call), std::slice::from_ref(&err_pair))
                .is_none()
        );
        let nudge = tracker.observe(std::slice::from_ref(&call), std::slice::from_ref(&err_pair));
        assert!(nudge.is_some());
        assert!(nudge.unwrap().contains("[loop-guard]"));

        // A successful edit resets the streak.
        let edit_call = ToolCall {
            id: "e1".into(),
            name: "edit_file".into(),
            arguments_json: r#"{"path":"src/lib.rs"}"#.into(),
        };
        let ok_res = ToolResult {
            tool_call_id: "e1".into(),
            name: "edit_file".into(),
            output: "ok".into(),
            is_error: false,
            duration_ms: None,
        };
        assert!(tracker.observe(&[edit_call], &[(ok_res, now)]).is_none());
        assert!(tracker.observe(&[call], &[err_pair]).is_none());
    }

    #[tokio::test]
    async fn prefetches_read_only_tool_during_sse_stream_without_double_execution() {
        struct StreamingBatchProvider {
            step: AtomicUsize,
        }

        #[async_trait]
        impl ModelProvider for StreamingBatchProvider {
            async fn complete(
                &self,
                _req: &CompletionRequest,
            ) -> Result<InferenceResponse, LlmError> {
                unreachable!("complete_stream should be used")
            }

            async fn complete_stream(
                &self,
                _req: &CompletionRequest,
                on_delta: &(dyn Fn(StreamDelta) + Send + Sync),
            ) -> Result<InferenceResponse, LlmError> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let c1 = ToolCall {
                        id: "p1".into(),
                        name: "counted_read".into(),
                        arguments_json: r#"{"k":"first"}"#.into(),
                    };
                    let c2 = ToolCall {
                        id: "p2".into(),
                        name: "counted_read".into(),
                        arguments_json: r#"{"k":"second"}"#.into(),
                    };
                    // Emit c1 ready early while stream is still generating c2!
                    on_delta(StreamDelta::ToolCallReady(c1.clone()));
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                    Ok(InferenceResponse {
                        model: "stream-test".into(),
                        content: String::new(),
                        reasoning_content: None,
                        reasoning_signature: None,
                        tool_calls: vec![c1, c2],
                        prompt_cache_hit_tokens: None,
                        usage: None,
                        finish_reason: None,
                    })
                } else {
                    Ok(InferenceResponse {
                        model: "stream-test".into(),
                        content: "all done".into(),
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

        struct CountedReadTool(Arc<AtomicUsize>);

        #[async_trait]
        impl Tool for CountedReadTool {
            fn is_read_only(&self) -> bool {
                true
            }
            fn schema(&self) -> ToolSchema {
                ToolSchema {
                    name: "counted_read".into(),
                    description: "Counted read-only tool".into(),
                    parameters: serde_json::json!({"type":"object"}),
                }
            }
            async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(format!("read:{}", args["k"].as_str().unwrap_or("")))
            }
        }

        let exec_count = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(CountedReadTool(exec_count.clone())));
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let engine = HarnessEngine::new(
            Arc::new(StreamingBatchProvider {
                step: AtomicUsize::new(0),
            }),
            Arc::new(LocalProcessSandbox),
            store.clone(),
            registry,
            "You are Dive.",
            "stream-test",
        );

        let tid = ThreadId::new();
        let ans = engine
            .run_turn(
                tid,
                WhaleId("88".repeat(32)),
                "read both",
                &SandboxPolicy::strict(PathBuf::from("/tmp")),
            )
            .await
            .unwrap();
        assert_eq!(ans, "all done");
        // Must execute each call exactly once (c1 reused from prefetch, c2 executed in batch).
        assert_eq!(exec_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn workspace_subagents_execute_genuinely_in_parallel_with_host_env_and_model_effort() {
        struct SlowWorkspaceSubProvider {
            in_flight: Arc<AtomicUsize>,
            max_in_flight: Arc<AtomicUsize>,
            saw_env_and_high: Arc<AtomicUsize>,
            saw_env_and_low: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ModelProvider for SlowWorkspaceSubProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<InferenceResponse, LlmError> {
                let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
                if req.system_prompt.contains("Host Environment")
                    && req.system_prompt.contains("test-os")
                {
                    if req.reasoning_effort == ReasoningEffort::High {
                        self.saw_env_and_high.fetch_add(1, Ordering::SeqCst);
                    } else if req.reasoning_effort == ReasoningEffort::Low {
                        self.saw_env_and_low.fetch_add(1, Ordering::SeqCst);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(InferenceResponse {
                    model: req.model.clone(),
                    content: "worker done".into(),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                    usage: None,
                    finish_reason: None,
                })
            }
        }

        let dir = std::env::temp_dir().join(format!("dive-sub-par-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let saw_env_and_high = Arc::new(AtomicUsize::new(0));
        let saw_env_and_low = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn ModelProvider> = Arc::new(SlowWorkspaceSubProvider {
            in_flight,
            max_in_flight: max_in_flight.clone(),
            saw_env_and_high: saw_env_and_high.clone(),
            saw_env_and_low: saw_env_and_low.clone(),
        });
        let sandbox: Arc<dyn SandboxRunner> = Arc::new(LocalProcessSandbox);
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let mut registry = ToolRegistry::new();
        register_default_tools(&mut registry);
        let sub_reg = register_subagent_tool(
            &mut registry,
            provider.clone(),
            sandbox.clone(),
            "deepseek-reasoner",
            ReasoningEffort::High,
        );
        sub_reg.set_host_env("- OS: test-os");

        let engine = HarnessEngine::new(
            provider,
            sandbox,
            store,
            registry,
            "You are Dive.",
            "deepseek-reasoner",
        );
        let policy = SandboxPolicy::strict(dir.clone());
        let calls = vec![
            ToolCall {
                id: "w1".into(),
                name: "subagent".into(),
                arguments_json: r#"{"task":"implement api.rs","mode":"workspace"}"#.into(),
            },
            ToolCall {
                id: "w2".into(),
                name: "subagent".into(),
                arguments_json:
                    r#"{"task":"update config docs","mode":"workspace","reasoning_effort":"low"}"#
                        .into(),
            },
        ];

        let (results, cancelled) = engine
            .execute_tool_batch(&calls, &policy, None, None, &|_| {})
            .await;
        assert!(!cancelled);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|(r, _)| !r.is_error));
        // Both workspace subagents must run concurrently (not serialized)!
        assert!(max_in_flight.load(Ordering::SeqCst) >= 2);
        // w1 inherits parent High effort; w2 uses model-selected Low effort.
        assert_eq!(saw_env_and_high.load(Ordering::SeqCst), 1);
        assert_eq!(saw_env_and_low.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn todo_write_supports_parallel_batch_execution() {
        let tool = TodoWriteTool::default();
        assert!(tool.supports_parallel_batch(&serde_json::json!({})));
    }

    #[tokio::test]
    async fn subagent_injects_owned_files_into_child_prompt() {
        struct CapturePromptProvider {
            captured_sys: Arc<std::sync::Mutex<Option<String>>>,
        }
        #[async_trait]
        impl ModelProvider for CapturePromptProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<InferenceResponse, dive_llm::LlmError> {
                *self.captured_sys.lock().unwrap() = Some(req.system_prompt.clone());
                Ok(InferenceResponse {
                    model: req.model.clone(),
                    content: "done".into(),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                    usage: None,
                    finish_reason: None,
                })
            }
        }

        let dir = std::env::temp_dir().join(format!("dive-sub-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let captured = Arc::new(std::sync::Mutex::new(None));
        let provider: Arc<dyn ModelProvider> = Arc::new(CapturePromptProvider {
            captured_sys: captured.clone(),
        });
        let sandbox: Arc<dyn SandboxRunner> = Arc::new(LocalProcessSandbox);
        let sub = SubagentTool::new(
            provider,
            sandbox,
            "deepseek-reasoner",
            ReasoningEffort::High,
        );
        let schema = sub.schema();
        assert!(schema.parameters["properties"]["files"].is_object());
        assert!(
            schema.parameters["properties"]["max_steps"]["description"]
                .as_str()
                .unwrap()
                .contains("1..=64, default 24")
        );

        let policy = SandboxPolicy::strict(dir.clone());
        let ctx = ToolContext {
            sandbox: &LocalProcessSandbox,
            policy: &policy,
            thread_id: None,
        };
        let out = sub
            .execute(
                &ctx,
                serde_json::json!({
                    "task": "Write API handlers",
                    "mode": "workspace",
                    "files": ["src/api/mod.rs", "src/api/routes.rs"]
                }),
            )
            .await
            .unwrap();
        assert!(out.contains("done"));
        let sys = captured.lock().unwrap().clone().unwrap();
        assert!(sys.contains("Assigned File Ownership"));
        assert!(sys.contains("- `src/api/mod.rs`"));
        assert!(sys.contains("- `src/api/routes.rs`"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mixed_batch_records_independent_per_tool_duration_ms() {
        struct SlowWriteTool;
        #[async_trait]
        impl Tool for SlowWriteTool {
            fn schema(&self) -> dive_llm::ToolSchema {
                dive_llm::ToolSchema {
                    name: "slow_op".into(),
                    description: "Sleeps 120ms".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }
            async fn execute(
                &self,
                _ctx: &ToolContext<'_>,
                _args: Value,
            ) -> Result<String, String> {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                Ok("slow-done".into())
            }
        }

        struct FastWriteTool;
        #[async_trait]
        impl Tool for FastWriteTool {
            fn schema(&self) -> dive_llm::ToolSchema {
                dive_llm::ToolSchema {
                    name: "fast_op".into(),
                    description: "Returns immediately".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }
            async fn execute(
                &self,
                _ctx: &ToolContext<'_>,
                _args: Value,
            ) -> Result<String, String> {
                Ok("fast-done".into())
            }
        }

        let dir = std::env::temp_dir().join(format!("dive-dur-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let provider: Arc<dyn ModelProvider> = Arc::new(MockDeepSeek {
            calls: AtomicUsize::new(0),
        });
        let sandbox: Arc<dyn SandboxRunner> = Arc::new(LocalProcessSandbox);
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SlowWriteTool));
        reg.register(Arc::new(FastWriteTool));
        let engine = HarnessEngine::new(provider, sandbox, store, reg, "sys", "deepseek-chat");

        let policy = SandboxPolicy::strict(dir.clone());
        let calls = vec![
            ToolCall {
                id: "c-slow".into(),
                name: "slow_op".into(),
                arguments_json: "{}".into(),
            },
            ToolCall {
                id: "c-fast".into(),
                name: "fast_op".into(),
                arguments_json: "{}".into(),
            },
        ];
        let (results, cancelled) = engine
            .execute_tool_batch(&calls, &policy, None, None, &|_| {})
            .await;
        assert!(!cancelled);
        assert_eq!(results.len(), 2);

        let slow_ms = results[0].0.duration_ms.expect("slow_op duration_ms");
        let fast_ms = results[1].0.duration_ms.expect("fast_op duration_ms");
        assert!(slow_ms >= 90, "expected slow_op >= 90ms, got {slow_ms}ms");
        assert!(
            fast_ms < 50,
            "fast_op duration_ms must exclude sibling wait time, got {fast_ms}ms"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn harness_recovers_from_rejected_encrypted_reasoning_and_respects_fresh_context() {
        struct RecoveringProvider {
            calls: AtomicUsize,
            seen_prompts: std::sync::Mutex<Vec<Vec<InferenceMessage>>>,
        }

        #[async_trait]
        impl ModelProvider for RecoveringProvider {
            async fn complete(
                &self,
                req: &CompletionRequest,
            ) -> Result<dive_proto::InferenceResponse, LlmError> {
                self.seen_prompts.lock().unwrap().push(req.messages.clone());
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate provider rejecting stale encrypted reasoning signature on first call.
                    return Err(LlmError::Api {
                        status: 400,
                        body: "invalid_encrypted_content: thinking signature mismatch".into(),
                    });
                }
                Ok(dive_proto::InferenceResponse {
                    model: req.model.clone(),
                    content: "Recovered cleanly!".into(),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                    usage: None,
                    finish_reason: Some("stop".into()),
                })
            }
        }

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let tid = ThreadId::new();
        let whale = WhaleId("aa".repeat(32));
        let now = Utc::now();
        store
            .upsert_thread(&dive_proto::ThreadSummary {
                id: tid,
                title: "Recovery Test".into(),
                worktree: None,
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
            })
            .unwrap();
        // Pre-clear history that must NOT leak past FreshContext boundary.
        store
            .append_event(
                tid,
                &ThreadEvent::UserMessage {
                    thread_id: tid,
                    turn_id: TurnId::new(),
                    author: whale.clone(),
                    content: "PRE_CLEAR_FORBIDDEN".into(),
                    images: vec![],
                    files: vec![],
                    timestamp: now,
                },
            )
            .unwrap();
        store
            .append_event(
                tid,
                &ThreadEvent::ContextHandoff {
                    thread_id: tid,
                    turn_id: TurnId::new(),
                    handoff_id: uuid::Uuid::new_v4(),
                    strategy: dive_proto::ContextHandoffStrategy::FreshContext,
                    from_provider: None,
                    from_model: None,
                    to_provider: "fresh".into(),
                    to_model: None,
                    source_thread_id: None,
                    reason: Some("fresh_session".into()),
                    selected_items: 0,
                    omitted_items: 0,
                    omitted_item_ids: vec![],
                    covered_from_turn: 0,
                    covered_to_turn: 0,
                    delivery_status: dive_proto::ContextHandoffDeliveryStatus::Native,
                    summary: "Started a fresh session.".into(),
                    timestamp: now,
                },
            )
            .unwrap();
        // External ImportedContext handoff after FreshContext MUST be injected as System context.
        store
            .append_event(
                tid,
                &ThreadEvent::ContextHandoff {
                    thread_id: tid,
                    turn_id: TurnId::new(),
                    handoff_id: uuid::Uuid::new_v4(),
                    strategy: dive_proto::ContextHandoffStrategy::ImportedContext,
                    from_provider: Some("remote-mac".into()),
                    from_model: None,
                    to_provider: "local".into(),
                    to_model: None,
                    source_thread_id: None,
                    reason: Some("imported_thread".into()),
                    selected_items: 2,
                    omitted_items: 0,
                    omitted_item_ids: vec![],
                    covered_from_turn: 1,
                    covered_to_turn: 1,
                    delivery_status: dive_proto::ContextHandoffDeliveryStatus::Native,
                    summary: "IMPORTED_WORK_SUMMARY".into(),
                    timestamp: now,
                },
            )
            .unwrap();

        let provider = Arc::new(RecoveringProvider {
            calls: AtomicUsize::new(0),
            seen_prompts: std::sync::Mutex::new(Vec::new()),
        });
        let engine = HarnessEngine::new(
            provider.clone(),
            Arc::new(LocalProcessSandbox),
            store.clone(),
            ToolRegistry::new(),
            "sys",
            "gpt-5",
        );
        let policy = SandboxPolicy::read_only(std::env::temp_dir());
        let seen_handoff_chunk = Arc::new(AtomicBool::new(false));
        let flag = seen_handoff_chunk.clone();
        let ans = engine
            .run_turn_streaming(tid, whale, "Continue please", &policy, &move |ch| {
                if matches!(ch, TurnStreamChunk::ContextHandoff(_)) {
                    flag.store(true, Ordering::SeqCst);
                }
            })
            .await
            .unwrap();

        assert_eq!(ans, "Recovered cleanly!");
        assert!(seen_handoff_chunk.load(Ordering::SeqCst));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        let prompts = provider.seen_prompts.lock().unwrap();
        let all_text: String = prompts[1]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!all_text.contains("PRE_CLEAR_FORBIDDEN"));
        assert!(all_text.contains("IMPORTED_WORK_SUMMARY"));
    }
}

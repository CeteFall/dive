use crate::tools::{
    FindFilesTool, ListDirTool, ReadFileTool, SearchTextTool, register_default_tools_with_jobs,
    register_web_tools,
};
use crate::{CancelSignal, HarnessEngine, Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use chrono::Utc;
use dive_llm::{ModelProvider, ToolSchema};
use dive_proto::{ReasoningEffort, ThreadId, ThreadSummary, TurnStreamChunk, WhaleId};
use dive_sandbox::{JobRegistry, SandboxPolicy, SandboxRunner};
use dive_store::{EventStore, SqliteStore};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const DEFAULT_SUBAGENT_MAX_STEPS: usize = 24;
const MAX_SUBAGENT_STEPS: usize = 60;
const MAX_SUBAGENT_RETURN_BYTES: usize = 48_000;
const DEFAULT_WAIT_SECS: u64 = 60;
const MAX_WAIT_SECS: u64 = 300;

#[derive(Debug, Clone)]
enum SubagentState {
    Running,
    Completed { output: String, elapsed_secs: f64 },
    Failed { error: String, elapsed_secs: f64 },
}

struct SubagentEntry {
    id: String,
    mode: String,
    task_preview: String,
    started_at: Instant,
    steps_seen: Arc<AtomicUsize>,
    out_tokens: Arc<AtomicU64>,
    cancel: CancelSignal,
    done: Arc<Notify>,
    state: Arc<Mutex<SubagentState>>,
    notified_done: AtomicBool,
}

/// Registry tracking background subagents spawned during a parent agent session.
/// Dropping the registry automatically signals cancellation to all still-running child agents.
#[derive(Default)]
pub struct SubagentRegistry {
    next_id: AtomicU64,
    entries: Mutex<HashMap<String, Arc<SubagentEntry>>>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_id(&self) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("sub-{seq}")
    }

    fn insert(&self, entry: Arc<SubagentEntry>) {
        if let Ok(mut map) = self.entries.lock() {
            map.insert(entry.id.clone(), entry);
        }
    }

    fn get(&self, id: &str) -> Option<Arc<SubagentEntry>> {
        self.entries.lock().ok()?.get(id).cloned()
    }

    fn list(&self) -> Vec<Arc<SubagentEntry>> {
        let mut items: Vec<Arc<SubagentEntry>> = self
            .entries
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        items.sort_by_key(|a| a.started_at);
        items
    }

    /// Atomically collects one-shot completion notices for background subagents that finished
    /// since the last check (and were not already collected via `subagent_output`).
    pub fn take_completed_notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        for item in self.list() {
            let st = item
                .state
                .lock()
                .map(|g| g.clone())
                .unwrap_or(SubagentState::Running);
            let status_text = match st {
                SubagentState::Running => continue,
                SubagentState::Completed { elapsed_secs, .. } => {
                    let steps = item.steps_seen.load(Ordering::Relaxed);
                    format!("completed ({elapsed_secs:.1}s, {steps} steps)")
                }
                SubagentState::Failed { elapsed_secs, .. } => {
                    format!("failed ({elapsed_secs:.1}s)")
                }
            };
            if !item.notified_done.swap(true, Ordering::AcqRel) {
                notices.push(format!(
                    "{} ({}) {status_text} — call `subagent_output` to collect",
                    item.id, item.mode
                ));
            }
        }
        notices
    }
}

impl Drop for SubagentRegistry {
    fn drop(&mut self) {
        if let Ok(map) = self.entries.lock() {
            for entry in map.values() {
                entry.cancel.cancel();
            }
        }
    }
}

fn truncate_subagent_body(answer: String) -> String {
    if answer.len() > MAX_SUBAGENT_RETURN_BYTES {
        let mut end = MAX_SUBAGENT_RETURN_BYTES;
        while end > 0 && !answer.is_char_boundary(end) {
            end -= 1;
        }
        format!(
            "{}\n... [subagent output truncated from {} bytes]",
            &answer[..end],
            answer.len()
        )
    } else {
        answer
    }
}

fn preview_task(task: &str) -> String {
    let one_line: String = task
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .take(96)
        .collect();
    one_line.trim().to_string()
}

/// Isolated child agent tool that executes a scoped subtask in an ephemeral context window
/// so verbose file reads, disassembly/log scans, or independent builds/research do not bloat
/// the parent agent's KV context.
///
/// Supports both synchronous execution (`run_in_background: false`, default) and asynchronous
/// background execution (`run_in_background: true`, collected via `subagent_output`) so the
/// parent agent can overlap slow builds/research with main-line coding.
/// Child registries deliberately omit `subagent` to prevent unbounded recursion.
pub struct SubagentTool {
    provider: Arc<dyn ModelProvider>,
    sandbox: Arc<dyn SandboxRunner>,
    model: String,
    default_reasoning_effort: ReasoningEffort,
    registry: Arc<SubagentRegistry>,
}

impl SubagentTool {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        sandbox: Arc<dyn SandboxRunner>,
        model: impl Into<String>,
        default_reasoning_effort: ReasoningEffort,
    ) -> Self {
        Self::with_registry(
            provider,
            sandbox,
            model,
            default_reasoning_effort,
            Arc::new(SubagentRegistry::new()),
        )
    }

    pub fn with_registry(
        provider: Arc<dyn ModelProvider>,
        sandbox: Arc<dyn SandboxRunner>,
        model: impl Into<String>,
        default_reasoning_effort: ReasoningEffort,
        registry: Arc<SubagentRegistry>,
    ) -> Self {
        Self {
            provider,
            sandbox,
            model: model.into(),
            default_reasoning_effort,
            registry,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_child_engine(
        &self,
        policy: &SandboxPolicy,
        mode: &str,
        max_steps: usize,
        effort: ReasoningEffort,
    ) -> Result<(HarnessEngine, ThreadId, SandboxPolicy), String> {
        let mut child_registry = ToolRegistry::new();
        let child_policy = if mode == "read_only" {
            child_registry.register(Arc::new(ReadFileTool));
            child_registry.register(Arc::new(ListDirTool));
            child_registry.register(Arc::new(FindFilesTool));
            child_registry.register(Arc::new(SearchTextTool));
            register_web_tools(&mut child_registry, self.provider.clone());
            let mut p = SandboxPolicy::read_only(policy.worktree_root.clone());
            p.full_access = policy.full_access;
            p
        } else {
            // Dedicated JobRegistry ensures any background jobs started by the child are reaped
            // automatically when the subagent completes and drops its registry.
            let child_jobs = Arc::new(JobRegistry::new());
            register_default_tools_with_jobs(&mut child_registry, child_jobs);
            register_web_tools(&mut child_registry, self.provider.clone());
            policy.clone()
        };

        let store = Arc::new(
            SqliteStore::open_in_memory()
                .map_err(|e| format!("failed to create ephemeral subagent store: {e}"))?,
        );
        let thread_id = ThreadId::new();
        let now = Utc::now();
        store
            .upsert_thread(&ThreadSummary {
                id: thread_id,
                title: "subagent".into(),
                worktree: Some(policy.worktree_root.display().to_string()),
                shared_in_ocean: false,
                pinned: false,
                archived: false,
                created_at: now,
                updated_at: now,
            })
            .map_err(|e| format!("failed to initialize ephemeral subagent thread: {e}"))?;

        let system_prompt = format!(
            "You are a focused Dive subagent running in `{mode}` mode.\n\
             - Active working directory: `{}`\n\
             - Complete the delegated task autonomously within {max_steps} steps and return a concise, high-signal report with exact file paths, line numbers, symbol names, command results, and concrete conclusions.\n\
             - Batch independent read-only tool calls in parallel. Do not include filler or restate the prompt.",
            policy.worktree_root.display()
        );

        let child_engine = HarnessEngine::new(
            self.provider.clone(),
            self.sandbox.clone(),
            store,
            child_registry,
            system_prompt,
            self.model.clone(),
        )
        .with_reasoning_effort(effort)
        .with_max_steps(Some(max_steps));

        Ok((child_engine, thread_id, child_policy))
    }
}

/// Companion tool to inspect, wait on, or cancel background subagents launched with
/// `subagent(..., run_in_background: true)`.
pub struct SubagentOutputTool {
    registry: Arc<SubagentRegistry>,
}

impl SubagentOutputTool {
    pub fn new(registry: Arc<SubagentRegistry>) -> Self {
        Self { registry }
    }
}

/// Register the isolated `subagent` and `subagent_output` tools sharing a `SubagentRegistry`,
/// returning the registry so `HarnessEngine` can emit automatic background completion notices.
pub fn register_subagent_tool(
    registry: &mut ToolRegistry,
    provider: Arc<dyn ModelProvider>,
    sandbox: Arc<dyn SandboxRunner>,
    model: impl Into<String>,
    reasoning_effort: ReasoningEffort,
) -> Arc<SubagentRegistry> {
    let sub_registry = Arc::new(SubagentRegistry::new());
    registry.register(Arc::new(SubagentTool::with_registry(
        provider,
        sandbox,
        model,
        reasoning_effort,
        sub_registry.clone(),
    )));
    registry.register(Arc::new(SubagentOutputTool::new(sub_registry.clone())));
    sub_registry
}

#[async_trait]
impl Tool for SubagentTool {
    fn is_read_only_call(&self, args: &Value) -> bool {
        !matches!(args["mode"].as_str(), Some("workspace"))
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "subagent".into(),
            description: "Delegate a self-contained research, log/disassembly analysis, or independent build/setup subtask to an isolated child agent with its own fresh context window. Set `run_in_background: true` to launch asynchronously and keep coding in parallel (collect results later via `subagent_output`).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "Clear, self-contained task description including exact paths/symbols to inspect and what structured summary or artifacts to produce"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["read_only", "workspace"],
                        "description": "`read_only` (default, parallelizable) for codebase/log/web research; `workspace` for scoped builds/downloads/edits on disjoint files"
                    },
                    "run_in_background": {
                        "type": "boolean",
                        "description": "If true, spawn the subagent asynchronously and return immediately with a `subagent_id` so you can continue working in parallel and later call `subagent_output`"
                    },
                    "max_steps": {
                        "type": "integer",
                        "description": "Maximum tool-loop steps for the child agent (1..=60, default 24)"
                    },
                    "reasoning_effort": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high", "max"],
                        "description": "Optional reasoning effort override for this subagent"
                    }
                },
                "required": ["task"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let task = args["task"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing non-empty string argument `task`".to_string())?
            .to_string();

        let mode = match args["mode"].as_str().unwrap_or("read_only") {
            "read_only" => "read_only",
            "workspace" => {
                if ctx.policy.read_only {
                    return Err(
                        "parent sandbox is read-only; `mode: \"workspace\"` is not permitted"
                            .to_string(),
                    );
                }
                "workspace"
            }
            other => {
                return Err(format!(
                    "invalid subagent mode `{other}` (expected `read_only` or `workspace`)"
                ));
            }
        };

        let run_in_background = args["run_in_background"].as_bool().unwrap_or(false);
        let max_steps = args["max_steps"]
            .as_u64()
            .map(|n| (n as usize).clamp(1, MAX_SUBAGENT_STEPS))
            .unwrap_or(DEFAULT_SUBAGENT_MAX_STEPS);

        let effort = match args["reasoning_effort"].as_str() {
            Some("off") => ReasoningEffort::Off,
            Some("low") => ReasoningEffort::Low,
            Some("medium") => ReasoningEffort::Medium,
            Some("high") => ReasoningEffort::High,
            Some("max") => ReasoningEffort::Max,
            Some(other) => {
                return Err(format!("invalid reasoning_effort `{other}`"));
            }
            None => {
                // Step background subagents down one notch by default for faster parallel turnaround.
                if run_in_background {
                    match self.default_reasoning_effort {
                        ReasoningEffort::Max => ReasoningEffort::High,
                        ReasoningEffort::High => ReasoningEffort::Medium,
                        other => other,
                    }
                } else {
                    self.default_reasoning_effort
                }
            }
        };

        let (child_engine, thread_id, child_policy) =
            self.build_child_engine(ctx.policy, mode, max_steps, effort)?;

        let steps_seen = Arc::new(AtomicUsize::new(0));
        let out_tokens = Arc::new(AtomicU64::new(0));

        if run_in_background {
            let id = self.registry.alloc_id();
            let cancel = CancelSignal::new();
            let done = Arc::new(Notify::new());
            let state = Arc::new(Mutex::new(SubagentState::Running));
            let entry = Arc::new(SubagentEntry {
                id: id.clone(),
                mode: mode.to_string(),
                task_preview: preview_task(&task),
                started_at: Instant::now(),
                steps_seen: steps_seen.clone(),
                out_tokens: out_tokens.clone(),
                cancel: cancel.clone(),
                done: done.clone(),
                state: state.clone(),
                notified_done: AtomicBool::new(false),
            });
            self.registry.insert(entry.clone());

            let started_at = entry.started_at;
            let mode_owned = mode.to_string();
            let sub_id = id.clone();
            tokio::spawn(async move {
                let steps_cb = steps_seen.clone();
                let tokens_cb = out_tokens.clone();
                let res = child_engine
                    .run_turn_cancellable(
                        thread_id,
                        WhaleId("subagent".into()),
                        task,
                        vec![],
                        &child_policy,
                        None,
                        Some(&cancel),
                        &move |chunk| match chunk {
                            TurnStreamChunk::StepStarted { step } => {
                                steps_cb.fetch_max(step + 1, Ordering::Relaxed);
                            }
                            TurnStreamChunk::Usage(u) => {
                                tokens_cb.fetch_add(u.completion_tokens, Ordering::Relaxed);
                            }
                            _ => {}
                        },
                    )
                    .await;
                let elapsed_secs = started_at.elapsed().as_secs_f64();
                let next_state = match res {
                    Ok(answer) => {
                        let steps = steps_seen.load(Ordering::Relaxed);
                        let completion_tokens = out_tokens.load(Ordering::Relaxed);
                        let body = truncate_subagent_body(answer);
                        SubagentState::Completed {
                            output: format!(
                                "[subagent {sub_id} ({mode_owned}) completed in {steps} step(s), {completion_tokens} output tokens, {elapsed_secs:.1}s]\n{body}"
                            ),
                            elapsed_secs,
                        }
                    }
                    Err(e) => SubagentState::Failed {
                        error: format!(
                            "[subagent {sub_id} ({mode_owned}) failed after {elapsed_secs:.1}s]: {e}"
                        ),
                        elapsed_secs,
                    },
                };
                if let Ok(mut guard) = state.lock() {
                    *guard = next_state;
                }
                done.notify_waiters();
            });

            return Ok(format!(
                "Started background subagent {id} (mode={mode}, max_steps={max_steps}).\n\
                 Continue working on independent tasks and call `subagent_output` with subagent_id=\"{id}\" when you need its result."
            ));
        }

        let steps_cb = steps_seen.clone();
        let tokens_cb = out_tokens.clone();
        let started_at = Instant::now();
        let answer = child_engine
            .run_turn_streaming(
                thread_id,
                WhaleId("subagent".into()),
                task,
                &child_policy,
                &move |chunk| match chunk {
                    TurnStreamChunk::StepStarted { step } => {
                        steps_cb.fetch_max(step + 1, Ordering::Relaxed);
                    }
                    TurnStreamChunk::Usage(u) => {
                        tokens_cb.fetch_add(u.completion_tokens, Ordering::Relaxed);
                    }
                    _ => {}
                },
            )
            .await
            .map_err(|e| format!("subagent failed: {e}"))?;

        let steps = steps_seen.load(Ordering::Relaxed);
        let completion_tokens = out_tokens.load(Ordering::Relaxed);
        let elapsed_secs = started_at.elapsed().as_secs_f64();
        let body = truncate_subagent_body(answer);

        Ok(format!(
            "[subagent ({mode}) completed in {steps} step(s), {completion_tokens} output tokens, {elapsed_secs:.1}s]\n{body}"
        ))
    }
}

#[async_trait]
impl Tool for SubagentOutputTool {
    fn is_read_only(&self) -> bool {
        true
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "subagent_output".into(),
            description: "Check status, wait for completion, or cancel background subagents started with `subagent(..., run_in_background: true)`. Omit `subagent_id` to list all background subagents.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "subagent_id": {
                        "type": "string",
                        "description": "Background subagent ID (e.g. `sub-1`). Omit to list all background subagents."
                    },
                    "wait_secs": {
                        "type": "integer",
                        "description": "Seconds to wait for completion (0..=300, default 60; pass 0 for a non-blocking status check)"
                    },
                    "cancel": {
                        "type": "boolean",
                        "description": "If true, cancel the specified background subagent"
                    }
                }
            }),
        }
    }

    async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let Some(sub_id) = args["subagent_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            let items = self.registry.list();
            if items.is_empty() {
                return Ok("No background subagents.".into());
            }
            let mut lines = Vec::with_capacity(items.len());
            for item in items {
                let st = item
                    .state
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or(SubagentState::Running);
                let steps = item.steps_seen.load(Ordering::Relaxed);
                let toks = item.out_tokens.load(Ordering::Relaxed);
                let status_str = match st {
                    SubagentState::Running => {
                        format!(
                            "running ({:.1}s, {steps} steps, {toks} tok)",
                            item.started_at.elapsed().as_secs_f64()
                        )
                    }
                    SubagentState::Completed { elapsed_secs, .. } => {
                        format!("completed ({elapsed_secs:.1}s, {steps} steps, {toks} tok)")
                    }
                    SubagentState::Failed { elapsed_secs, .. } => {
                        format!("failed ({elapsed_secs:.1}s, {steps} steps, {toks} tok)")
                    }
                };
                lines.push(format!(
                    "- {} [{}] {} — {}",
                    item.id, item.mode, status_str, item.task_preview
                ));
            }
            return Ok(lines.join("\n"));
        };

        let entry = self
            .registry
            .get(sub_id)
            .ok_or_else(|| format!("unknown background subagent `{sub_id}`"))?;

        if args["cancel"].as_bool().unwrap_or(false) {
            entry.notified_done.store(true, Ordering::Release);
            entry.cancel.cancel();
            return Ok(format!("Cancellation requested for subagent {sub_id}."));
        }

        let wait_secs = args["wait_secs"]
            .as_u64()
            .map(|n| n.min(MAX_WAIT_SECS))
            .unwrap_or(DEFAULT_WAIT_SECS);

        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        loop {
            let notified = entry.done.notified();
            let snapshot = entry
                .state
                .lock()
                .map(|g| g.clone())
                .unwrap_or(SubagentState::Running);
            match snapshot {
                SubagentState::Completed { output, .. } => {
                    entry.notified_done.store(true, Ordering::Release);
                    return Ok(output);
                }
                SubagentState::Failed { error, .. } => {
                    entry.notified_done.store(true, Ordering::Release);
                    return Err(error);
                }
                SubagentState::Running => {
                    let now = Instant::now();
                    if now >= deadline {
                        let elapsed = entry.started_at.elapsed().as_secs_f64();
                        let steps = entry.steps_seen.load(Ordering::Relaxed);
                        let toks = entry.out_tokens.load(Ordering::Relaxed);
                        return Ok(format!(
                            "Subagent {sub_id} ({}) is still running ({elapsed:.1}s elapsed, {steps} step(s), {toks} output tokens). Call `subagent_output` again later to collect its result.",
                            entry.mode
                        ));
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let _ = tokio::time::timeout(remaining, notified).await;
                }
            }
        }
    }
}

use crate::tools::{
    FindFilesTool, ListDirTool, ReadFileTool, SearchTextTool, register_default_tools_with_jobs,
    register_web_tools,
};
use crate::{CancelSignal, HarnessEngine, Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use chrono::Utc;
use dive_llm::{ModelProvider, ToolSchema};
use dive_proto::{
    ReasoningEffort, SubagentActivity, SubagentRunStatus, ThreadId, ThreadSummary, TurnStreamChunk,
    WhaleId,
};
use dive_sandbox::{JobRegistry, SandboxPolicy, SandboxRunner};
use dive_store::{EventStore, SqliteStore};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const DEFAULT_SUBAGENT_MAX_STEPS: usize = 24;
const MAX_SUBAGENT_STEPS: usize = 64;
const MAX_SUBAGENT_RETURN_BYTES: usize = 48_000;
const DEFAULT_WAIT_SECS: u64 = 60;
const MAX_WAIT_SECS: u64 = 300;

pub type SubagentObserver = Arc<dyn Fn(SubagentActivity) + Send + Sync>;

#[derive(Debug, Clone)]
enum SubagentState {
    Running,
    Completed { output: String, elapsed_secs: f64 },
    Failed { error: String, elapsed_secs: f64 },
}

struct SubagentEntry {
    id: String,
    mode: String,
    background: bool,
    task_preview: String,
    started_at: Instant,
    steps_seen: Arc<AtomicUsize>,
    out_tokens: Arc<AtomicU64>,
    cancel: CancelSignal,
    done: Arc<Notify>,
    state: Arc<Mutex<SubagentState>>,
    notified_done: AtomicBool,
}

/// Registry tracking subagents spawned during a parent agent session.
/// Dropping the registry automatically signals cancellation to all still-running child agents.
#[derive(Default)]
pub struct SubagentRegistry {
    next_id: AtomicU64,
    entries: Mutex<HashMap<String, Arc<SubagentEntry>>>,
    observer: Mutex<Option<SubagentObserver>>,
    parent_store: Mutex<Option<Arc<dyn EventStore>>>,
    host_env: Mutex<Option<String>>,
    context_window: Mutex<Option<usize>>,
    max_output_tokens: Mutex<Option<u32>>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure the effective context window inherited by spawned child subagents.
    pub fn set_context_window(&self, context_window: Option<usize>) {
        if let Ok(mut guard) = self.context_window.lock() {
            *guard = context_window;
        }
    }

    fn context_window(&self) -> Option<usize> {
        self.context_window.lock().ok().and_then(|g| *g)
    }

    /// Configure the default max output tokens inherited by spawned child subagents.
    pub fn set_max_output_tokens(&self, max_output_tokens: Option<u32>) {
        if let Ok(mut guard) = self.max_output_tokens.lock() {
            *guard = max_output_tokens;
        }
    }

    fn max_output_tokens(&self) -> Option<u32> {
        self.max_output_tokens.lock().ok().and_then(|g| *g)
    }

    /// Attach a cached host environment summary injected into child subagent prompts so
    /// workers know available OS/PATH tools without wasting steps probing.
    pub fn set_host_env(&self, summary: impl Into<String>) {
        if let Ok(mut guard) = self.host_env.lock() {
            *guard = Some(summary.into());
        }
    }

    fn host_env(&self) -> Option<String> {
        self.host_env.lock().ok().and_then(|g| g.clone())
    }

    /// Attach a live observer invoked whenever any subagent starts, progresses, or finishes.
    pub fn set_observer(&self, observer: SubagentObserver) {
        if let Ok(mut guard) = self.observer.lock() {
            *guard = Some(observer);
        }
    }

    /// Attach the parent session's persistent `EventStore` so child subagent transcripts are
    /// persisted under their own `child_thread_id` (without polluting top-level `threads`).
    pub fn set_parent_store(&self, store: Arc<dyn EventStore>) {
        if let Ok(mut guard) = self.parent_store.lock() {
            *guard = Some(store);
        }
    }

    fn parent_store(&self) -> Option<Arc<dyn EventStore>> {
        self.parent_store.lock().ok().and_then(|g| g.clone())
    }

    fn emit(&self, activity: SubagentActivity) {
        let obs = self.observer.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = obs {
            cb(activity);
        }
    }

    /// Request cancellation of a running subagent by its ID (e.g. `sub-1`).
    pub fn cancel_by_id(&self, id: &str) -> bool {
        let Some(entry) = self.get(id) else {
            return false;
        };
        entry.notified_done.store(true, Ordering::Release);
        entry.cancel.cancel();
        true
    }

    /// Cancel all subagents registered on this turn (e.g. when the parent turn is stopped).
    pub fn cancel_all(&self) {
        for entry in self.list() {
            entry.notified_done.store(true, Ordering::Release);
            entry.cancel.cancel();
        }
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
    ///
    /// Includes an inline preview of the subagent's result (up to 1,600 chars) so the parent
    /// agent does not need to spend an extra round-trip polling `subagent_output` for routine
    /// completions.
    pub fn take_completed_notices(&self) -> Vec<String> {
        const MAX_INLINE_PREVIEW_CHARS: usize = 1_600;
        let mut notices = Vec::new();
        for item in self.list() {
            if !item.background {
                continue;
            }
            let st = item
                .state
                .lock()
                .map(|g| g.clone())
                .unwrap_or(SubagentState::Running);
            let body = match st {
                SubagentState::Running => continue,
                SubagentState::Completed {
                    output,
                    elapsed_secs,
                } => {
                    let steps = item.steps_seen.load(Ordering::Relaxed);
                    let trimmed = output.trim();
                    if trimmed.is_empty() {
                        format!(
                            "{} ({}) completed ({elapsed_secs:.1}s, {steps} steps, empty output)",
                            item.id, item.mode
                        )
                    } else if trimmed.chars().count() <= MAX_INLINE_PREVIEW_CHARS {
                        format!(
                            "{} ({}) completed ({elapsed_secs:.1}s, {steps} steps; complete output below — no need to call `subagent_output`):\n{trimmed}",
                            item.id, item.mode
                        )
                    } else {
                        let preview: String =
                            trimmed.chars().take(MAX_INLINE_PREVIEW_CHARS).collect();
                        format!(
                            "{} ({}) completed ({elapsed_secs:.1}s, {steps} steps; preview below — call `subagent_output` only if you need the remainder):\n{preview}\n...[truncated]",
                            item.id, item.mode
                        )
                    }
                }
                SubagentState::Failed {
                    error,
                    elapsed_secs,
                } => {
                    let preview: String = error.trim().chars().take(400).collect();
                    format!(
                        "{} ({}) failed ({elapsed_secs:.1}s): {preview}",
                        item.id, item.mode
                    )
                }
            };
            if !item.notified_done.swap(true, Ordering::AcqRel) {
                notices.push(body);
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

fn summarize_subagent_tool_call(call: &dive_proto::ToolCall) -> String {
    let v: Value = serde_json::from_str(&call.arguments_json).unwrap_or(Value::Null);
    let detail = match call.name.as_str() {
        "read_file" | "write_file" | "edit_file" => v["path"].as_str().unwrap_or(""),
        "search_text" => v["query"].as_str().unwrap_or(""),
        "find_files" => v["pattern"].as_str().unwrap_or(""),
        "run_command" => v["command"]
            .as_str()
            .or_else(|| v["program"].as_str())
            .unwrap_or(""),
        "web_search" => v["query"].as_str().unwrap_or(""),
        "web_fetch" => v["url"].as_str().unwrap_or(""),
        _ => "",
    };
    let clipped = preview_task(detail);
    if clipped.is_empty() {
        call.name.clone()
    } else {
        let short: String = clipped.chars().take(48).collect();
        format!("{}: {short}", call.name)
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
/// so verbose file reads, log scans, or independent subtasks do not bloat the parent agent's
/// context window.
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
        owned_files: &[String],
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

        let thread_id = ThreadId::new();
        let store: Arc<dyn EventStore> = if let Some(parent_store) = self.registry.parent_store() {
            // Write child events directly into the parent store under `thread_id` without
            // inserting a top-level `threads` row so the main sidebar stays clean while
            // subagent transcripts remain persisted and inspectable via `GetThreadEvents`.
            parent_store
        } else {
            let mem = Arc::new(
                SqliteStore::open_in_memory()
                    .map_err(|e| format!("failed to create ephemeral subagent store: {e}"))?,
            );
            let now = Utc::now();
            mem.upsert_thread(&ThreadSummary {
                id: thread_id,
                title: "subagent".into(),
                worktree: Some(policy.worktree_root.display().to_string()),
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
            .map_err(|e| format!("failed to initialize ephemeral subagent thread: {e}"))?;
            mem
        };

        let env_block = self
            .registry
            .host_env()
            .map(|e| format!("\n## Host Environment\n{e}\n"))
            .unwrap_or_default();
        let ownership_block = if owned_files.is_empty() {
            String::new()
        } else {
            let list = owned_files
                .iter()
                .map(|p| format!("- `{p}`"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "\n## Assigned File Ownership\n\
                 You own and may create/modify ONLY these workspace paths (sibling workers may run concurrently on other files):\n\
                 {list}\n\
                 Do not edit files outside this list; report any needed cross-file interface adjustments to the coordinator.\n"
            )
        };
        let system_prompt = format!(
            "You are a focused Dive subagent running in `{mode}` mode.\n\
             - Active working directory (default cwd for all tools): `{}`\n\
             {env_block}\
             {ownership_block}\
             - Complete ONLY the delegated subtask autonomously within {max_steps} steps and stay strictly within the files/scope assigned by the coordinator.\n\
             - Keep per-step reasoning concise and action-oriented. Batch independent read-only calls and disjoint `write_file`/`edit_file` calls in parallel. Return a high-signal report with exact file paths, public interfaces/symbols written, command results, and any caveats.",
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
        .with_max_steps(Some(max_steps))
        .with_context_window(self.registry.context_window())
        .with_max_output_tokens(self.registry.max_output_tokens());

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

    fn supports_parallel_batch(&self, _args: &Value) -> bool {
        // Multiple subagents emitted in the same step ALWAYS execute concurrently (including
        // `mode: "workspace"` workers assigned disjoint files/subsystems), multiplying effective
        // LLM decode throughput across workers.
        true
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "subagent".into(),
            description: "Delegate a self-contained research or implementation subtask to a worker agent with a fresh, isolated LLM context window sharing the same local workspace directory on disk. Edits made in `mode: \"workspace\"` are immediately visible to the parent and sibling workers. Multiple `subagent` calls emitted in the same step execute concurrently (pass disjoint `files` ownership when delegating parallel `workspace` edits). Set `run_in_background: true` to continue working while a worker runs and collect results via `subagent_output`.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "Clear, self-contained task description including exact paths/symbols to inspect and what structured summary or changes to produce"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["read_only", "workspace"],
                        "description": "`read_only` (default) for codebase/log/web research; `workspace` to edit files or run commands directly in the shared workspace directory (pass disjoint `files` when running parallel workers)"
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of disjoint workspace file paths this worker owns (for `mode: \"workspace\"`). Injected into the worker's prompt so concurrent workspace subagents never overwrite each other's files."
                    },
                    "run_in_background": {
                        "type": "boolean",
                        "description": "If true, spawn the subagent asynchronously and return immediately with a `subagent_id` so you can continue working in parallel and later call `subagent_output`"
                    },
                    "max_steps": {
                        "type": "integer",
                        "description": "Maximum tool-loop steps for the child agent (1..=64, default 24)"
                    },
                    "reasoning_effort": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high", "max"],
                        "description": "Optional reasoning effort override for this subagent (`low`/`medium` for routine inspection or simple tasks; `high`/`max` for complex design or debugging). Omit to inherit the parent session's reasoning effort."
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
            None => self.default_reasoning_effort,
        };

        let owned_files: Vec<String> = args["files"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let (child_engine, thread_id, child_policy) =
            self.build_child_engine(ctx.policy, mode, max_steps, effort, &owned_files)?;

        let id = self.registry.alloc_id();
        let steps_seen = Arc::new(AtomicUsize::new(0));
        let out_tokens = Arc::new(AtomicU64::new(0));
        let cancel = CancelSignal::new();
        let done = Arc::new(Notify::new());
        let state = Arc::new(Mutex::new(SubagentState::Running));
        let started_at = Instant::now();
        let task_preview = preview_task(&task);
        let entry = Arc::new(SubagentEntry {
            id: id.clone(),
            mode: mode.to_string(),
            background: run_in_background,
            task_preview: task_preview.clone(),
            started_at,
            steps_seen: steps_seen.clone(),
            out_tokens: out_tokens.clone(),
            cancel: cancel.clone(),
            done: done.clone(),
            state: state.clone(),
            notified_done: AtomicBool::new(!run_in_background),
        });
        self.registry.insert(entry.clone());

        let make_snapshot = |status: SubagentRunStatus,
                             last_activity: Option<String>,
                             error: Option<String>,
                             steps: usize,
                             tokens: u64,
                             elapsed_ms: u64| SubagentActivity {
            subagent_id: id.clone(),
            child_thread_id: thread_id,
            task: task_preview.clone(),
            mode: mode.to_string(),
            background: run_in_background,
            status,
            steps,
            completion_tokens: tokens,
            elapsed_ms,
            last_activity,
            error,
        };

        self.registry.emit(make_snapshot(
            SubagentRunStatus::Running,
            Some("Starting…".into()),
            None,
            0,
            0,
            0,
        ));

        if run_in_background {
            let mode_owned = mode.to_string();
            let sub_id = id.clone();
            let reg_bg = self.registry.clone();
            let task_prev_bg = task_preview.clone();
            tokio::spawn(async move {
                let steps_cb = steps_seen.clone();
                let tokens_cb = out_tokens.clone();
                let reg_cb = reg_bg.clone();
                let sub_id_cb = sub_id.clone();
                let mode_cb = mode_owned.clone();
                let task_cb = task_prev_bg.clone();
                let res = child_engine
                    .run_turn_cancellable(
                        thread_id,
                        WhaleId("subagent".into()),
                        task,
                        vec![],
                        vec![],
                        &child_policy,
                        None,
                        Some(&cancel),
                        &move |chunk| {
                            let activity_label = match chunk {
                                TurnStreamChunk::StepStarted { step } => {
                                    steps_cb.fetch_max(step + 1, Ordering::Relaxed);
                                    Some(format!("Step {}", step + 1))
                                }
                                TurnStreamChunk::ToolInvoked(ref call) => {
                                    Some(summarize_subagent_tool_call(call))
                                }
                                TurnStreamChunk::Usage(u) => {
                                    tokens_cb.fetch_add(u.completion_tokens, Ordering::Relaxed);
                                    None
                                }
                                _ => return,
                            };
                            reg_cb.emit(SubagentActivity {
                                subagent_id: sub_id_cb.clone(),
                                child_thread_id: thread_id,
                                task: task_cb.clone(),
                                mode: mode_cb.clone(),
                                background: true,
                                status: SubagentRunStatus::Running,
                                steps: steps_cb.load(Ordering::Relaxed),
                                completion_tokens: tokens_cb.load(Ordering::Relaxed),
                                elapsed_ms: started_at.elapsed().as_millis() as u64,
                                last_activity: activity_label,
                                error: None,
                            });
                        },
                    )
                    .await;
                let elapsed_ms = started_at.elapsed().as_millis() as u64;
                let elapsed_secs = elapsed_ms as f64 / 1000.0;
                let steps = steps_seen.load(Ordering::Relaxed);
                let completion_tokens = out_tokens.load(Ordering::Relaxed);
                let was_cancelled = cancel.is_cancelled();
                let (next_state, final_status, err_text) = match res {
                    Ok(answer) => {
                        let body = truncate_subagent_body(answer);
                        (
                            SubagentState::Completed {
                                output: format!(
                                    "[subagent {sub_id} ({mode_owned}) completed in {steps} step(s), {completion_tokens} output tokens, {elapsed_secs:.1}s]\n{body}"
                                ),
                                elapsed_secs,
                            },
                            SubagentRunStatus::Completed,
                            None,
                        )
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let st = if was_cancelled || msg.contains("cancelled") {
                            SubagentRunStatus::Cancelled
                        } else {
                            SubagentRunStatus::Failed
                        };
                        (
                            SubagentState::Failed {
                                error: format!(
                                    "[subagent {sub_id} ({mode_owned}) failed after {elapsed_secs:.1}s]: {msg}"
                                ),
                                elapsed_secs,
                            },
                            st,
                            Some(msg),
                        )
                    }
                };
                if let Ok(mut guard) = state.lock() {
                    *guard = next_state;
                }
                reg_bg.emit(SubagentActivity {
                    subagent_id: sub_id,
                    child_thread_id: thread_id,
                    task: task_prev_bg,
                    mode: mode_owned,
                    background: true,
                    status: final_status,
                    steps,
                    completion_tokens,
                    elapsed_ms,
                    last_activity: None,
                    error: err_text,
                });
                done.notify_waiters();
            });

            return Ok(format!(
                "Started background subagent {id} (mode={mode}, max_steps={max_steps}).\n\
                 Continue working on independent tasks and call `subagent_output` with subagent_id=\"{id}\" when you need its result."
            ));
        }

        let steps_cb = steps_seen.clone();
        let tokens_cb = out_tokens.clone();
        let reg_cb = self.registry.clone();
        let sub_id_cb = id.clone();
        let mode_cb = mode.to_string();
        let task_cb = task_preview.clone();
        let res = child_engine
            .run_turn_cancellable(
                thread_id,
                WhaleId("subagent".into()),
                task,
                vec![],
                vec![],
                &child_policy,
                None,
                Some(&cancel),
                &move |chunk| {
                    let activity_label = match chunk {
                        TurnStreamChunk::StepStarted { step } => {
                            steps_cb.fetch_max(step + 1, Ordering::Relaxed);
                            Some(format!("Step {}", step + 1))
                        }
                        TurnStreamChunk::ToolInvoked(ref call) => {
                            Some(summarize_subagent_tool_call(call))
                        }
                        TurnStreamChunk::Usage(u) => {
                            tokens_cb.fetch_add(u.completion_tokens, Ordering::Relaxed);
                            None
                        }
                        _ => return,
                    };
                    reg_cb.emit(SubagentActivity {
                        subagent_id: sub_id_cb.clone(),
                        child_thread_id: thread_id,
                        task: task_cb.clone(),
                        mode: mode_cb.clone(),
                        background: false,
                        status: SubagentRunStatus::Running,
                        steps: steps_cb.load(Ordering::Relaxed),
                        completion_tokens: tokens_cb.load(Ordering::Relaxed),
                        elapsed_ms: started_at.elapsed().as_millis() as u64,
                        last_activity: activity_label,
                        error: None,
                    });
                },
            )
            .await;

        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        let elapsed_secs = elapsed_ms as f64 / 1000.0;
        let steps = steps_seen.load(Ordering::Relaxed);
        let completion_tokens = out_tokens.load(Ordering::Relaxed);
        match res {
            Ok(answer) => {
                let body = truncate_subagent_body(answer);
                let formatted = format!(
                    "[subagent {id} ({mode}) completed in {steps} step(s), {completion_tokens} output tokens, {elapsed_secs:.1}s]\n{body}"
                );
                if let Ok(mut guard) = state.lock() {
                    *guard = SubagentState::Completed {
                        output: formatted.clone(),
                        elapsed_secs,
                    };
                }
                self.registry.emit(make_snapshot(
                    SubagentRunStatus::Completed,
                    None,
                    None,
                    steps,
                    completion_tokens,
                    elapsed_ms,
                ));
                done.notify_waiters();
                Ok(formatted)
            }
            Err(e) => {
                let msg = e.to_string();
                let st = if cancel.is_cancelled() || msg.contains("cancelled") {
                    SubagentRunStatus::Cancelled
                } else {
                    SubagentRunStatus::Failed
                };
                if let Ok(mut guard) = state.lock() {
                    *guard = SubagentState::Failed {
                        error: msg.clone(),
                        elapsed_secs,
                    };
                }
                self.registry.emit(make_snapshot(
                    st,
                    None,
                    Some(msg.clone()),
                    steps,
                    completion_tokens,
                    elapsed_ms,
                ));
                done.notify_waiters();
                Err(format!("subagent failed: {msg}"))
            }
        }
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
            let items: Vec<_> = self
                .registry
                .list()
                .into_iter()
                .filter(|i| i.background)
                .collect();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_notice_inlines_result_preview_once_and_cancels_on_cancel_all() {
        let reg = SubagentRegistry::new();
        let entry = Arc::new(SubagentEntry {
            id: "sub-1".into(),
            mode: "workspace".into(),
            background: true,
            task_preview: "build module".into(),
            started_at: Instant::now(),
            steps_seen: Arc::new(AtomicUsize::new(3)),
            out_tokens: Arc::new(AtomicU64::new(420)),
            cancel: CancelSignal::new(),
            done: Arc::new(Notify::new()),
            state: Arc::new(Mutex::new(SubagentState::Completed {
                output: "Implemented src/net.rs cleanly.".into(),
                elapsed_secs: 12.4,
            })),
            notified_done: AtomicBool::new(false),
        });
        let running = Arc::new(SubagentEntry {
            id: "sub-2".into(),
            mode: "workspace".into(),
            background: true,
            task_preview: "long task".into(),
            started_at: Instant::now(),
            steps_seen: Arc::new(AtomicUsize::new(1)),
            out_tokens: Arc::new(AtomicU64::new(10)),
            cancel: CancelSignal::new(),
            done: Arc::new(Notify::new()),
            state: Arc::new(Mutex::new(SubagentState::Running)),
            notified_done: AtomicBool::new(false),
        });
        reg.insert(entry);
        reg.insert(running.clone());

        let first = reg.take_completed_notices();
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("Implemented src/net.rs cleanly."));
        assert!(first[0].contains("no need to call `subagent_output`"));
        assert!(reg.take_completed_notices().is_empty());

        reg.cancel_all();
        assert!(running.cancel.is_cancelled());
    }
}

//! Agent Core thread & context-handoff tools for Layer-2 `dive-harness`.
//!
//! Mirrors T3 Code's core thread/handoff MCP tools directly inside Dive's native tool registry:
//! - `thread_read`: read any thread's messages/activity & recover omitted handoff items via
//!   `item_id` + `text_offset` pagination (mirrors `t3_thread_read`).
//! - `thread_list`: list threads in the store newest-first (mirrors `t3_thread_list`).
//! - `thread_handoff`: prepare a portable context handoff packet, fork the current thread,
//!   merge a forked thread's delta back into its parent, or propose a cross-environment/provider
//!   handoff move (mirrors `t3_thread_handoff` + fork/merge-back context transfers).
//! - `worktree_handoff`: move the current thread from a project root into a fresh isolated Git
//!   worktree via a Layer-3 injected callback (mirrors `t3_worktree_handoff`).

use crate::handoff::{
    DEFAULT_HANDOFF_TOKEN_CAP, ThreadReadQuery, handoff_byte_cap, make_fork_delta_summary,
    prepare_handoff_packet, read_thread_timeline,
};
use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use chrono::Utc;
use dive_llm::ToolSchema;
use dive_proto::{
    ContextHandoffDeliveryStatus, ContextHandoffStrategy, ThreadEvent, ThreadId, ThreadReadView,
    TurnId,
};
use dive_store::EventStore;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use uuid::Uuid;

/// Result returned by a Layer-3 [`WorktreeHandoffHandler`] when moving a thread into a fresh
/// isolated Git worktree.
#[derive(Debug, Clone)]
pub struct WorktreeHandoffResult {
    pub worktree_path: String,
    pub project_root: String,
    pub branch: String,
}

/// Trait-injected Layer-3 hook allowing `worktree_handoff` in `dive-harness` to provision an
/// isolated Git worktree and rebind the thread without introducing an upward crate dependency.
#[async_trait]
pub trait WorktreeHandoffHandler: Send + Sync {
    async fn handoff_to_worktree(
        &self,
        thread_id: ThreadId,
        branch: Option<String>,
        base_ref: Option<String>,
        continuation_prompt: Option<String>,
    ) -> Result<WorktreeHandoffResult, String>;
}

/// Register Dive's native Agent Core thread & context-handoff tools (`thread_read`, `thread_list`,
/// `thread_handoff`, and optionally `worktree_handoff`).
pub fn register_thread_tools(
    registry: &mut ToolRegistry,
    store: Arc<dyn EventStore>,
    worktree_handler: Option<Arc<dyn WorktreeHandoffHandler>>,
) {
    registry.register(Arc::new(ThreadReadTool::new(store.clone())));
    registry.register(Arc::new(ThreadListTool::new(store.clone())));
    registry.register(Arc::new(ThreadHandoffTool::new(store)));
    if let Some(handler) = worktree_handler {
        registry.register(Arc::new(WorktreeHandoffTool::new(handler)));
    }
}

fn resolve_thread_id(
    store: &dyn EventStore,
    raw_id: Option<&str>,
    current: Option<ThreadId>,
) -> Result<ThreadId, String> {
    match raw_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => current.ok_or_else(|| "no active thread_id in context; pass `thread_id` explicitly".into()),
        Some(s) => {
            if let Ok(uuid) = Uuid::parse_str(s) {
                return Ok(ThreadId(uuid));
            }
            let lower = s.to_ascii_lowercase();
            let threads = store.list_threads().map_err(|e| e.to_string())?;
            let matches: Vec<ThreadId> = threads
                .into_iter()
                .filter(|t| t.id.0.to_string().to_ascii_lowercase().starts_with(&lower))
                .map(|t| t.id)
                .collect();
            match matches.as_slice() {
                [only] => Ok(*only),
                [] => Err(format!("thread `{s}` not found")),
                _ => Err(format!(
                    "thread prefix `{s}` is ambiguous ({} matches); provide a longer UUID",
                    matches.len()
                )),
            }
        }
    }
}

/// Read any thread's conversation or full activity timeline, including recovering omitted items
/// from a context handoff via `item_id` + `text_offset` pagination (mirrors `t3_thread_read`).
pub struct ThreadReadTool {
    store: Arc<dyn EventStore>,
}

impl ThreadReadTool {
    pub fn new(store: Arc<dyn EventStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for ThreadReadTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "thread_read".into(),
            description: "Read a Dive thread's conversation or activity timeline. Defaults to the current thread if `thread_id` is omitted. Use `view: \"messages\"` (default) or `view: \"activity\"` (all messages, tool calls, commands, file changes, compactions, and handoffs). Newest first by default; paginate older with `before_position=earlier_position`, or read from the start with `after_position=-1` then `after_position=next_position`. To recover an omitted item referenced in a context handoff, pass `view: \"activity\"`, `item_id: \"ev-...\"`, and `max_chars_per_item: 4000`; continue truncated text with `text_offset=next_text_offset` until null.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "thread_id": {
                        "type": "string",
                        "description": "Thread UUID or unique hex prefix (omit for the current thread)."
                    },
                    "view": {
                        "type": "string",
                        "enum": ["messages", "activity"],
                        "description": "Timeline view: `messages` (default) or `activity` (includes tools, commands, file changes, and subagents)."
                    },
                    "item_id": {
                        "type": "string",
                        "description": "Exact item ID (e.g. `ev-12`) to fetch directly, e.g. an omitted item from a context handoff."
                    },
                    "after_position": {
                        "type": "integer",
                        "description": "Read items strictly after this 0-based position (`-1` starts from the beginning)."
                    },
                    "before_position": {
                        "type": "integer",
                        "description": "Read items strictly before this 0-based position (use `earlier_position` to page backwards)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of items to return (default 10, max 100)."
                    },
                    "max_chars_per_item": {
                        "type": "integer",
                        "description": "Maximum characters per item's text (default 500 for list, 4000 for `item_id`)."
                    },
                    "text_offset": {
                        "type": "integer",
                        "description": "Character offset when continuing a truncated item fetched with `item_id`."
                    }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let store = self.store.clone();
        let current_tid = ctx.thread_id;
        let raw_id = args
            .get("thread_id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let view = match args.get("view").and_then(Value::as_str) {
            Some("activity") => ThreadReadView::Activity,
            _ => ThreadReadView::Messages,
        };
        let query = ThreadReadQuery {
            view,
            item_id: args
                .get("item_id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            after_position: args.get("after_position").and_then(Value::as_i64),
            before_position: args
                .get("before_position")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            max_chars_per_item: args
                .get("max_chars_per_item")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            text_offset: args
                .get("text_offset")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
        };

        tokio::task::spawn_blocking(move || {
            let tid = resolve_thread_id(store.as_ref(), raw_id.as_deref(), current_tid)?;
            let thread = store
                .get_thread(tid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("thread `{}` not found", tid.0))?;
            let events = store.load_events_with_seq(tid).map_err(|e| e.to_string())?;
            let resp = read_thread_timeline(thread, &events, &query);
            serde_json::to_string_pretty(&resp).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("thread_read worker failed: {e}"))?
    }
}

/// Lists threads stored in Dive newest-first (mirrors `t3_thread_list`).
pub struct ThreadListTool {
    store: Arc<dyn EventStore>,
}

impl ThreadListTool {
    pub fn new(store: Arc<dyn EventStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for ThreadListTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "thread_list".into(),
            description: "List Dive threads newest first (with optional title/path filter and pagination) so you can locate related sessions, forks, or parent threads to inspect with `thread_read`.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive substring filter matched against thread title, worktree, or branch."
                    },
                    "include_archived": {
                        "type": "boolean",
                        "description": "Include archived/settled threads (default false)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of threads to return (default 20, max 100)."
                    },
                    "cursor": {
                        "type": "integer",
                        "description": "0-based pagination offset (default 0)."
                    }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let store = self.store.clone();
        let current_tid = ctx.thread_id;
        let filter = args
            .get("query")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let include_archived = args
            .get("include_archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 100))
            .unwrap_or(20);
        let cursor = args
            .get("cursor")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);

        tokio::task::spawn_blocking(move || {
            let mut threads = store.list_threads().map_err(|e| e.to_string())?;
            threads.retain(|t| include_archived || !t.archived);
            if let Some(q) = filter.as_deref() {
                threads.retain(|t| {
                    t.title.to_ascii_lowercase().contains(q)
                        || t.worktree
                            .as_deref()
                            .is_some_and(|w| w.to_ascii_lowercase().contains(q))
                        || t.worktree_branch
                            .as_deref()
                            .is_some_and(|b| b.to_ascii_lowercase().contains(q))
                });
            }
            let total = threads.len();
            let page: Vec<Value> = threads
                .into_iter()
                .skip(cursor)
                .take(limit)
                .map(|t| {
                    json!({
                        "thread_id": t.id.0.to_string(),
                        "title": t.title,
                        "is_current": Some(t.id) == current_tid,
                        "worktree": t.worktree,
                        "worktree_branch": t.worktree_branch,
                        "parent_thread_id": t.parent_thread_id.map(|p| p.0.to_string()),
                        "pinned": t.pinned,
                        "archived": t.archived,
                        "updated_at": t.updated_at.to_rfc3339(),
                    })
                })
                .collect();
            let next_cursor = if cursor + page.len() < total {
                Some(cursor + page.len())
            } else {
                None
            };
            serde_json::to_string_pretty(&json!({
                "total": total,
                "threads": page,
                "next_cursor": next_cursor,
            }))
            .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("thread_list worker failed: {e}"))?
    }
}

/// Native Agent Core context-handoff tool (mirrors `t3_thread_handoff` plus fork / merge-back /
/// portable packet preparation).
pub struct ThreadHandoffTool {
    store: Arc<dyn EventStore>,
}

impl ThreadHandoffTool {
    pub fn new(store: Arc<dyn EventStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for ThreadHandoffTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "thread_handoff".into(),
            description: "Manage context handoffs for this thread (or a specified `thread_id`). Actions:\n- `prepare_packet`: build a T3-style budget-bounded portable context handoff packet with omitted item IDs.\n- `fork`: fork this thread into a new child thread with `parent_thread_id` lineage and fresh provider bindings so another provider/model can continue with full context.\n- `merge_back`: summarize this forked thread's delta and record a `fork_delta_summary` handoff into its parent (or `target_thread_id`).\n- `propose_move`: record a handoff proposal card (`target_environment` / `target_provider` / `target_model` / `continuation_prompt`) asking the user to confirm moving this thread.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["prepare_packet", "fork", "merge_back", "propose_move"],
                        "description": "Handoff operation to perform (default: `propose_move` when `target_environment` or `target_provider` is given, else `prepare_packet`)."
                    },
                    "thread_id": {
                        "type": "string",
                        "description": "Source thread UUID (omit for the current thread)."
                    },
                    "target_thread_id": {
                        "type": "string",
                        "description": "Destination thread UUID for `merge_back` (defaults to this thread's `parent_thread_id`)."
                    },
                    "target_environment": {
                        "type": "string",
                        "description": "Suggested destination environment ID or label for `propose_move`."
                    },
                    "target_provider": {
                        "type": "string",
                        "description": "Suggested destination provider ID for `propose_move`."
                    },
                    "target_model": {
                        "type": "string",
                        "description": "Suggested destination model for `propose_move`."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional title for the new forked thread (`action: \"fork\"`)."
                    },
                    "continuation_prompt": {
                        "type": "string",
                        "description": "Remaining work or continuation instructions to carry across the handoff."
                    },
                    "token_budget": {
                        "type": "integer",
                        "description": "Optional token cap for `prepare_packet` (default 16000, max 64000)."
                    }
                }
            }),
        }
    }

    fn is_read_only_call(&self, args: &Value) -> bool {
        matches!(
            args.get("action").and_then(Value::as_str),
            Some("prepare_packet")
        )
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let store = self.store.clone();
        let current_tid = ctx.thread_id;
        let raw_tid = args
            .get("thread_id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let raw_target_tid = args
            .get("target_thread_id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let target_env = args
            .get("target_environment")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let target_provider = args
            .get("target_provider")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let target_model = args
            .get("target_model")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let continuation = args
            .get("continuation_prompt")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let token_budget = args
            .get("token_budget")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_HANDOFF_TOKEN_CAP);

        let action = args
            .get("action")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if target_env.is_some() || target_provider.is_some() {
                    "propose_move".into()
                } else {
                    "prepare_packet".into()
                }
            });

        tokio::task::spawn_blocking(move || {
            let tid = resolve_thread_id(store.as_ref(), raw_tid.as_deref(), current_tid)?;
            let thread = store
                .get_thread(tid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("thread `{}` not found", tid.0))?;
            let events = store.load_events_with_seq(tid).map_err(|e| e.to_string())?;

            match action.as_str() {
                "prepare_packet" => {
                    let byte_cap = handoff_byte_cap(token_budget);
                    let pkt = prepare_handoff_packet(
                        tid,
                        &events,
                        ContextHandoffStrategy::FullThread,
                        0,
                        &HashSet::new(),
                        0,
                        &[],
                        byte_cap,
                        continuation.as_deref(),
                    )
                    .map_err(|e| e.to_string())?;
                    match pkt {
                        Some(p) => serde_json::to_string_pretty(&json!({
                            "status": "ready",
                            "thread_id": tid.0.to_string(),
                            "strategy": p.strategy.as_wire_str(),
                            "covered_turns": { "from": p.covered_from_turn, "to": p.covered_to_turn },
                            "selected_items": p.selected_items,
                            "omitted_items": p.omitted_items,
                            "omitted_item_ids": p.omitted_item_ids,
                            "context": p.rendered_context,
                        }))
                        .map_err(|e| e.to_string()),
                        None => Ok(json!({
                            "status": "empty",
                            "thread_id": tid.0.to_string(),
                            "message": "No historical conversation items since the latest context boundary."
                        })
                        .to_string()),
                    }
                }
                "fork" => {
                    let forked = store
                        .fork_thread(tid, title.as_deref(), None)
                        .map_err(|e| e.to_string())?;
                    if let Some(note) = continuation.as_deref() {
                        let ev = ThreadEvent::ContextHandoff {
                            thread_id: forked.id,
                            turn_id: TurnId::new(),
                            handoff_id: Uuid::new_v4(),
                            strategy: ContextHandoffStrategy::ForkContext,
                            from_provider: None,
                            from_model: None,
                            to_provider: "fork".into(),
                            to_model: None,
                            source_thread_id: Some(tid),
                            reason: Some("agent_fork".into()),
                            selected_items: events.len(),
                            omitted_items: 0,
                            omitted_item_ids: vec![],
                            covered_from_turn: 1,
                            covered_to_turn: 1,
                            delivery_status: ContextHandoffDeliveryStatus::Native,
                            summary: format!(
                                "Forked from thread {} ({}).\n\nContinuation instructions:\n{note}",
                                tid.0, thread.title
                            ),
                            timestamp: Utc::now(),
                        };
                        store.append_event(forked.id, &ev).map_err(|e| e.to_string())?;
                    }
                    serde_json::to_string_pretty(&json!({
                        "status": "forked",
                        "source_thread_id": tid.0.to_string(),
                        "forked_thread_id": forked.id.0.to_string(),
                        "title": forked.title,
                        "worktree": forked.worktree,
                    }))
                    .map_err(|e| e.to_string())
                }
                "merge_back" => {
                    let target_tid = match raw_target_tid.as_deref() {
                        Some(raw) => resolve_thread_id(store.as_ref(), Some(raw), None)?,
                        None => thread.parent_thread_id.ok_or_else(|| {
                            "this thread has no `parent_thread_id`; pass `target_thread_id` explicitly"
                                .to_string()
                        })?,
                    };
                    if target_tid == tid {
                        return Err("cannot merge a thread back into itself".into());
                    }
                    let _ = store
                        .get_thread(target_tid)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("target thread `{}` not found", target_tid.0))?;
                    let mut delta_summary = make_fork_delta_summary(tid, target_tid, &events);
                    if let Some(note) = continuation.as_deref() {
                        delta_summary.push_str(&format!("\n\nContinuation notes:\n{note}"));
                    }
                    let handoff_id = Uuid::new_v4();
                    let ev = ThreadEvent::ContextHandoff {
                        thread_id: target_tid,
                        turn_id: TurnId::new(),
                        handoff_id,
                        strategy: ContextHandoffStrategy::ForkDelta,
                        from_provider: None,
                        from_model: None,
                        to_provider: "parent".into(),
                        to_model: None,
                        source_thread_id: Some(tid),
                        reason: Some("merge_back".into()),
                        selected_items: events.len(),
                        omitted_items: 0,
                        omitted_item_ids: vec![],
                        covered_from_turn: 1,
                        covered_to_turn: 1,
                        delivery_status: ContextHandoffDeliveryStatus::Pending,
                        summary: delta_summary.clone(),
                        timestamp: Utc::now(),
                    };
                    store
                        .append_event(target_tid, &ev)
                        .map_err(|e| e.to_string())?;
                    serde_json::to_string_pretty(&json!({
                        "status": "merged_back",
                        "handoff_id": handoff_id.to_string(),
                        "source_thread_id": tid.0.to_string(),
                        "target_thread_id": target_tid.0.to_string(),
                        "summary": delta_summary,
                    }))
                    .map_err(|e| e.to_string())
                }
                "propose_move" => {
                    let destination = target_provider
                        .clone()
                        .or_else(|| target_env.clone())
                        .unwrap_or_else(|| "target_environment".into());
                    let mut summary = format!("Proposed moving this thread to `{destination}`");
                    if let Some(ref m) = target_model {
                        summary.push_str(&format!(" (model: {m})"));
                    }
                    summary.push('.');
                    if let Some(ref cont) = continuation {
                        summary.push_str(&format!("\n\nContinuation prompt:\n{cont}"));
                    }
                    let handoff_id = Uuid::new_v4();
                    let ev = ThreadEvent::ContextHandoff {
                        thread_id: tid,
                        turn_id: TurnId::new(),
                        handoff_id,
                        strategy: ContextHandoffStrategy::MoveProposal,
                        from_provider: None,
                        from_model: None,
                        to_provider: destination.clone(),
                        to_model: target_model.clone(),
                        source_thread_id: Some(tid),
                        reason: Some("agent_move_proposal".into()),
                        selected_items: 0,
                        omitted_items: 0,
                        omitted_item_ids: vec![],
                        covered_from_turn: 0,
                        covered_to_turn: 0,
                        delivery_status: ContextHandoffDeliveryStatus::Pending,
                        summary: summary.clone(),
                        timestamp: Utc::now(),
                    };
                    store.append_event(tid, &ev).map_err(|e| e.to_string())?;
                    serde_json::to_string_pretty(&json!({
                        "state": "proposed",
                        "handoff_id": handoff_id.to_string(),
                        "destination": destination,
                        "model": target_model,
                        "message": format!("Recorded a handoff proposal to `{destination}`. End your turn so the user can switch provider/environment or accept the move."),
                    }))
                    .map_err(|e| e.to_string())
                }
                other => Err(format!(
                    "unknown `action` `{other}`; expected one of: prepare_packet, fork, merge_back, propose_move"
                )),
            }
        })
        .await
        .map_err(|e| format!("thread_handoff worker failed: {e}"))?
    }
}

/// Move the current thread into a fresh Dive-managed isolated Git worktree (mirrors `t3_worktree_handoff`).
pub struct WorktreeHandoffTool {
    handler: Arc<dyn WorktreeHandoffHandler>,
}

impl WorktreeHandoffTool {
    pub fn new(handler: Arc<dyn WorktreeHandoffHandler>) -> Self {
        Self { handler }
    }
}

#[async_trait]
impl Tool for WorktreeHandoffTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "worktree_handoff".into(),
            description: "Move the current thread from the repository root into a fresh isolated Dive-managed Git worktree on a new branch, re-anchoring subsequent tool runs and ACP sessions with full context handoff.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "branch": {
                        "type": "string",
                        "description": "Optional Git branch name for the new worktree."
                    },
                    "base_ref": {
                        "type": "string",
                        "description": "Optional base Git ref (e.g. `origin/main`, `main`, `HEAD`)."
                    },
                    "continuation_prompt": {
                        "type": "string",
                        "description": "Optional summary of remaining work to carry into the new worktree."
                    }
                }
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        if ctx.policy.read_only {
            return Err("worktree_handoff is disabled in read-only sandbox mode".into());
        }
        let thread_id = ctx
            .thread_id
            .ok_or_else(|| "worktree_handoff requires an active Dive thread".to_string())?;
        let branch = args
            .get("branch")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let base_ref = args
            .get("base_ref")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let continuation_prompt = args
            .get("continuation_prompt")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let res = self
            .handler
            .handoff_to_worktree(thread_id, branch, base_ref, continuation_prompt)
            .await?;

        serde_json::to_string_pretty(&json!({
            "status": "handed_off",
            "thread_id": thread_id.0.to_string(),
            "worktree_path": res.worktree_path,
            "project_root": res.project_root,
            "branch": res.branch,
            "message": "Thread moved to isolated Git worktree. Subsequent turns and ACP sessions will run in the new worktree with full context handoff."
        }))
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::{ThreadSummary, ToolCall, ToolResult, WhaleId};
    use dive_sandbox::{LocalProcessSandbox, SandboxPolicy};
    use dive_store::SqliteStore;

    fn seed_thread(store: &SqliteStore, title: &str) -> ThreadId {
        let tid = ThreadId::new();
        let now = Utc::now();
        store
            .upsert_thread(&ThreadSummary {
                id: tid,
                title: title.into(),
                worktree: Some("/tmp/repo".into()),
                project_root: Some("/tmp/repo".into()),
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
        let turn = TurnId::new();
        store
            .append_event(
                tid,
                &ThreadEvent::UserMessage {
                    thread_id: tid,
                    turn_id: turn,
                    author: WhaleId("aa".repeat(32)),
                    content: "Implement context handoff".into(),
                    images: vec![],
                    files: vec![],
                    timestamp: now,
                },
            )
            .unwrap();
        store
            .append_event(
                tid,
                &ThreadEvent::ToolInvoked {
                    thread_id: tid,
                    turn_id: turn,
                    call: ToolCall {
                        id: "tc-1".into(),
                        name: "run_command".into(),
                        arguments_json: r#"{"command":"cargo check"}"#.into(),
                    },
                    brief: None,
                    reasoning_content: None,
                    reasoning_signature: None,
                    usage: None,
                    timestamp: now,
                },
            )
            .unwrap();
        store
            .append_event(
                tid,
                &ThreadEvent::ToolCompleted {
                    thread_id: tid,
                    turn_id: turn,
                    result: ToolResult {
                        tool_call_id: "tc-1".into(),
                        name: "run_command".into(),
                        output: format!("exit_code: 0\n{}", "ok-line\n".repeat(40)),
                        is_error: false,
                        duration_ms: Some(15),
                    },
                    timestamp: now,
                },
            )
            .unwrap();
        store
            .append_event(
                tid,
                &ThreadEvent::AssistantMessage {
                    thread_id: tid,
                    turn_id: turn,
                    content: "Context handoff implemented cleanly.".into(),
                    reasoning_summary: None,
                    usage: None,
                    timestamp: now,
                },
            )
            .unwrap();
        tid
    }

    struct StubWorktreeHandler;

    #[async_trait]
    impl WorktreeHandoffHandler for StubWorktreeHandler {
        async fn handoff_to_worktree(
            &self,
            _thread_id: ThreadId,
            branch: Option<String>,
            _base_ref: Option<String>,
            _continuation_prompt: Option<String>,
        ) -> Result<WorktreeHandoffResult, String> {
            Ok(WorktreeHandoffResult {
                worktree_path: "/tmp/wt/handoff-1".into(),
                project_root: "/tmp/repo".into(),
                branch: branch.unwrap_or_else(|| "dive/handoff".into()),
            })
        }
    }

    #[tokio::test]
    async fn thread_read_list_handoff_and_worktree_tools_work_end_to_end() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let tid = seed_thread(&store, "Handoff Core Test");
        let sandbox = LocalProcessSandbox;
        let policy = SandboxPolicy::strict(std::env::temp_dir());
        let ctx = ToolContext {
            sandbox: &sandbox,
            policy: &policy,
            thread_id: Some(tid),
        };

        // 1. thread_list discovers current thread
        let list_tool = ThreadListTool::new(store.clone());
        let listed: Value =
            serde_json::from_str(&list_tool.execute(&ctx, json!({"query": "handoff"})).await.unwrap())
                .unwrap();
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["threads"][0]["is_current"], true);

        // 2. thread_read recovers specific activity item with text_offset pagination
        let read_tool = ThreadReadTool::new(store.clone());
        let page1: Value = serde_json::from_str(
            &read_tool
                .execute(
                    &ctx,
                    json!({"view": "activity", "item_id": "ev-3", "max_chars_per_item": 80, "text_offset": 0}),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(page1["items"][0]["item_id"], "ev-3");
        assert_eq!(page1["items"][0]["text_truncated"], true);
        let next_off = page1["items"][0]["next_text_offset"].as_u64().unwrap();
        assert_eq!(next_off, 80);

        let page2: Value = serde_json::from_str(
            &read_tool
                .execute(
                    &ctx,
                    json!({"view": "activity", "item_id": "ev-3", "max_chars_per_item": 2000, "text_offset": next_off}),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(page2["items"][0]["text_truncated"], false);

        // 3. thread_handoff: prepare_packet, fork, merge_back, propose_move
        let handoff_tool = ThreadHandoffTool::new(store.clone());
        let pkt: Value = serde_json::from_str(
            &handoff_tool
                .execute(&ctx, json!({"action": "prepare_packet"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pkt["status"], "ready");
        assert!(pkt["context"].as_str().unwrap().contains("Implement context handoff"));

        let forked: Value = serde_json::from_str(
            &handoff_tool
                .execute(
                    &ctx,
                    json!({"action": "fork", "title": "Branch B", "continuation_prompt": "Explore alt"}),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        let forked_id = ThreadId(Uuid::parse_str(forked["forked_thread_id"].as_str().unwrap()).unwrap());
        assert_eq!(store.get_thread(forked_id).unwrap().unwrap().parent_thread_id, Some(tid));

        let forked_ctx = ToolContext {
            sandbox: &sandbox,
            policy: &policy,
            thread_id: Some(forked_id),
        };
        let merged: Value = serde_json::from_str(
            &handoff_tool
                .execute(&forked_ctx, json!({"action": "merge_back"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(merged["status"], "merged_back");
        let parent_events = store.load_events(tid).unwrap();
        assert!(parent_events.iter().any(|e| matches!(
            e,
            ThreadEvent::ContextHandoff {
                strategy: ContextHandoffStrategy::ForkDelta,
                ..
            }
        )));

        let proposal: Value = serde_json::from_str(
            &handoff_tool
                .execute(
                    &ctx,
                    json!({
                        "action": "propose_move",
                        "target_provider": "claude",
                        "continuation_prompt": "Finish integration"
                    }),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(proposal["state"], "proposed");
        assert_eq!(proposal["destination"], "claude");

        // 4. worktree_handoff respects read-only sandbox & succeeds in writable mode
        let wt_tool = WorktreeHandoffTool::new(Arc::new(StubWorktreeHandler));
        let ro_policy = SandboxPolicy::read_only(std::env::temp_dir());
        let ro_ctx = ToolContext {
            sandbox: &sandbox,
            policy: &ro_policy,
            thread_id: Some(tid),
        };
        assert!(wt_tool.execute(&ro_ctx, json!({})).await.is_err());

        let wt_res: Value = serde_json::from_str(
            &wt_tool
                .execute(&ctx, json!({"branch": "feat/wt-handoff"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(wt_res["status"], "handed_off");
        assert_eq!(wt_res["branch"], "feat/wt-handoff");
    }
}

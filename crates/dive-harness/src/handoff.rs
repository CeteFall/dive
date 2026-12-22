//! T3 Code-aligned Context Handoff engine & paginated timeline reader.
//!
//! Replicates T3 Code's deterministic, budget-bounded, priority-ordered context handoff model:
//! - Exact byte/token budget calculation (`handoff_budget`, `DIVE_CONTEXT_HANDOFF_TOKEN_CAP`).
//! - Priority-ordered lossless item selection (`select_history`):
//!   1. Most recent `user_message`
//!   2. Most recent `assistant_message`
//!   3. First `user_message` (preserves original task objective)
//!   4. Most recent non-turn activity item (command / file change / tool)
//!   5. Remaining turn items newest-to-oldest
//!   6. Remaining activity items newest-to-oldest
//!
//!   Items are emitted in chronological order with exact `omitted_item_ids` tracking (up to 20 newest, `<= budget/8`).
//! - Slash-command quoting (`quote_slash_commands`) via U+2060 so replayed history never
//!   accidentally triggers slash commands in external ACP harnesses.
//! - Command output tail-limiting (`limit_command_output`, 2,000 chars).
//! - Context boundary isolation (`FreshContext` / `/clear`).
//! - Paginated timeline recovery (`read_thread_timeline`) matching `t3_thread_read` (`view`,
//!   `item_id`, `text_offset`, `next_text_offset`, `after_position`, `before_position`).

use chrono::{DateTime, Utc};
use dive_proto::{
    ContextHandoffStrategy, SubagentRunStatus, ThreadEvent, ThreadId, ThreadReadResponse,
    ThreadReadView, ThreadSummary, ThreadTimelineItem, ToolCall, TurnId,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Default context handoff token cap (matches T3 Code `r0 = 16_000`).
pub const DEFAULT_HANDOFF_TOKEN_CAP: usize = 16_000;
/// Minimum clamped context handoff token cap (matches T3 Code `1024`).
pub const MIN_HANDOFF_TOKEN_CAP: usize = 1_024;
/// Maximum context handoff token cap & hard byte ceiling (matches T3 Code `i0 = 64_000`).
pub const MAX_HANDOFF_TOKEN_CAP: usize = 64_000;
/// Maximum command/tool output tail preserved per historical item (matches T3 Code `2_000`).
pub const MAX_COMMAND_OUTPUT_CHARS: usize = 2_000;
/// Maximum omitted item IDs listed in the handoff coverage header (matches T3 Code `20`).
pub const MAX_OMITTED_IDS_LISTED: usize = 20;
/// Maximum JSON response bytes for a single `thread_read` page.
pub const THREAD_READ_RESPONSE_BYTE_BUDGET: usize = 60_000;

/// Environment variable overriding the handoff token cap (mirrors `T3CODE_CONTEXT_HANDOFF_TOKEN_CAP`).
pub const HANDOFF_TOKEN_CAP_ENV: &str = "DIVE_CONTEXT_HANDOFF_TOKEN_CAP";

/// Read the configured handoff token cap from `DIVE_CONTEXT_HANDOFF_TOKEN_CAP` (clamped `1024..=64000`).
pub fn handoff_token_cap_from_env() -> usize {
    std::env::var(HANDOFF_TOKEN_CAP_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|v| v.clamp(MIN_HANDOFF_TOKEN_CAP, MAX_HANDOFF_TOKEN_CAP))
        .unwrap_or(DEFAULT_HANDOFF_TOKEN_CAP)
}

/// Converts a token cap to a byte cap, matching T3 Code's `Math.min(64_000, tokenCap * 4)`.
pub fn handoff_byte_cap(token_cap: usize) -> usize {
    MAX_HANDOFF_TOKEN_CAP.min(token_cap.saturating_mul(4))
}

/// Token allowance reserved for attachments in the incoming user prompt (matches T3 Code).
pub fn attachment_token_allowance(image_count: usize, file_count: usize) -> usize {
    image_count
        .saturating_mul(8_192)
        .saturating_add(file_count.saturating_mul(4_096))
}

/// Rough byte-based token estimate matching T3 Code's `Math.ceil(Buffer.byteLength(s) / 4)`.
pub fn estimate_handoff_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// Input parameters for calculating how many bytes of handoff history fit in the target session.
#[derive(Debug, Clone)]
pub struct HandoffBudgetInput<'a> {
    pub token_cap: usize,
    pub model_context_window: Option<usize>,
    pub provider_max_tokens: Option<usize>,
    pub used_tokens: Option<usize>,
    pub native_context_estimate: usize,
    pub user_text: &'a str,
    pub image_count: usize,
    pub file_count: usize,
}

/// Computes the byte budget available for a context handoff packet, mirroring T3 Code's `handoffBudget`.
pub fn handoff_budget(input: &HandoffBudgetInput<'_>) -> usize {
    let base_window = input
        .model_context_window
        .or(input.provider_max_tokens)
        .unwrap_or(128_000);
    let effective_window = match input.provider_max_tokens {
        Some(m) if m > 0 => base_window.min(m),
        _ => base_window,
    };
    let used = input.used_tokens.unwrap_or(input.native_context_estimate);
    let incoming_user_bytes = serde_json::to_string(input.user_text)
        .map(|s| s.len())
        .unwrap_or(input.user_text.len());
    let incoming = incoming_user_bytes
        .saturating_add(attachment_token_allowance(input.image_count, input.file_count));
    let min_reserve = if input.used_tokens.is_none() {
        effective_window.div_ceil(4)
    } else {
        0
    };
    let reserve = 16_000usize
        .max(min_reserve)
        .min(effective_window.div_ceil(2));
    let remaining = effective_window
        .saturating_sub(used)
        .saturating_sub(incoming)
        .saturating_sub(reserve);
    handoff_byte_cap(input.token_cap).min(remaining)
}

/// Neutralizes slash commands inside historical context by inserting U+2060 (`/\u{2060}`) after
/// leading or whitespace-preceded `/cmd` tokens (exact T3 Code `quoteSlashCommands` behavior).
pub fn quote_slash_commands(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len() + 16);
    let mut i = 0usize;
    let mut prev_is_ws_or_start = true;
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if ch == '/' && prev_is_ws_or_start {
            // Check if followed by 1+ non-whitespace, non-'/' chars ending at whitespace or EOF.
            let mut j = i + ch_len;
            let mut saw_token = false;
            let mut valid = true;
            while j < text.len() {
                let next_ch = text[j..].chars().next().unwrap();
                if next_ch.is_whitespace() {
                    break;
                }
                if next_ch == '/' {
                    valid = false;
                    break;
                }
                saw_token = true;
                j += next_ch.len_utf8();
            }
            if saw_token && valid {
                out.push('/');
                out.push('\u{2060}');
                i += ch_len;
                prev_is_ws_or_start = false;
                continue;
            }
        }
        out.push(ch);
        prev_is_ws_or_start = ch.is_whitespace();
        i += ch_len;
    }
    let _ = bytes;
    out
}

/// Returns `true` when `text` starts with a standalone slash command token (e.g. `/clear`, `/compact`).
pub fn is_slash_command_message(text: &str) -> bool {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix('/') else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_whitespace() || first == '/' {
        return false;
    }
    for ch in chars {
        if ch.is_whitespace() {
            return true;
        }
        if ch == '/' {
            return false;
        }
    }
    true
}

/// Returns `true` when a user prompt is a `/clear` or `/fresh` context-reset command.
pub fn is_fresh_context_command(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.eq_ignore_ascii_case("/clear") || trimmed.eq_ignore_ascii_case("/fresh")
}

/// Keeps at most the trailing `MAX_COMMAND_OUTPUT_CHARS` characters of a command/tool output,
/// prefixing `[truncated]\n` when trimmed (exact T3 Code `limitCommandOutput`).
pub fn limit_command_output(output: &str) -> String {
    let total_chars = output.chars().count();
    if total_chars <= MAX_COMMAND_OUTPUT_CHARS {
        return output.to_string();
    }
    let skip = total_chars - MAX_COMMAND_OUTPUT_CHARS;
    let tail: String = output.chars().skip(skip).collect();
    format!("[truncated]\n{tail}")
}

/// Normalized historical item extracted from Dive's append-only `ThreadEvent` log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoricalItem {
    pub seq: i64,
    pub item_id: String,
    pub thread_id: ThreadId,
    pub turn_id: Option<TurnId>,
    pub turn_ordinal: u64,
    pub role: &'static str,
    pub kind: &'static str,
    pub status: &'static str,
    pub provider_label: Option<String>,
    pub text: String,
}

impl HistoricalItem {
    pub fn is_turn_level(&self) -> bool {
        matches!(
            self.kind,
            "user_message" | "assistant_message" | "compaction" | "error" | "handoff"
        )
    }
}

/// Renders one historical item in T3 Code's canonical `[Historical ...]` envelope.
pub fn render_historical_item(item: &HistoricalItem) -> String {
    let turn_label = item
        .turn_id
        .map(|t| t.0.to_string())
        .unwrap_or_else(|| "imported".to_string());
    let provider_label = item.provider_label.as_deref().unwrap_or("none");
    format!(
        "[Historical {}; {}; thread={}; turn={}; item={}; provider={}; status={}]\n{}",
        item.role,
        item.kind,
        item.thread_id.0,
        turn_label,
        item.item_id,
        provider_label,
        item.status,
        item.text
    )
}

/// Computes the JSON response-item representation for cost estimation (matches T3 Code `historyResponseItems`).
fn history_response_items_json(items: &[HistoricalItem], coverage: &str) -> Value {
    let mut arr = Vec::with_capacity(items.len() + 1);
    arr.push(json!({
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": coverage }]
    }));
    for item in items {
        let content_type = if item.role == "user" {
            "input_text"
        } else {
            "output_text"
        };
        arr.push(json!({
            "type": "message",
            "role": item.role,
            "content": [{ "type": content_type, "text": render_historical_item(item) }]
        }));
    }
    Value::Array(arr)
}

/// Renders the full handoff text block from coverage header + chronologically ordered items.
pub fn render_history(items: &[HistoricalItem], coverage: &str) -> String {
    let mut parts = Vec::with_capacity(items.len() + 1);
    parts.push(coverage.to_string());
    for item in items {
        parts.push(render_historical_item(item));
    }
    parts.join("\n\n")
}

fn json_byte_len(v: &Value) -> usize {
    serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)
}

fn json_str_byte_len(s: &str) -> usize {
    serde_json::to_string(s).map(|j| j.len()).unwrap_or(s.len() + 2)
}

/// Conservative byte cost matching T3 Code `historyCost(items, coverage)`.
pub fn history_cost(items: &[HistoricalItem], coverage: &str) -> usize {
    let resp_len = json_byte_len(&history_response_items_json(items, coverage));
    let rendered_len = json_str_byte_len(&render_history(items, coverage));
    resp_len.max(rendered_len).saturating_add(256)
}

fn single_item_cost(item: &HistoricalItem) -> usize {
    let content_type = if item.role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    let rendered = render_historical_item(item);
    let resp_obj = json!({
        "type": "message",
        "role": item.role,
        "content": [{ "type": content_type, "text": rendered }]
    });
    let resp_cost = json_byte_len(&resp_obj).saturating_add(1);
    let text_cost = json_str_byte_len(&rendered).saturating_add(4);
    resp_cost.max(text_cost)
}

/// Result of priority-ordered history selection (`select_history`).
#[derive(Debug, Clone)]
pub struct SelectedHistory {
    pub messages: Vec<HistoricalItem>,
    pub context: String,
    pub omitted_items: usize,
    pub omitted_item_ids: Vec<String>,
}

/// Error returned when even the handoff coverage header cannot fit within the remaining budget
/// (triggers T3 Code's `handoff_budget_exhausted` fresh-session recovery fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffBudgetExhausted {
    pub budget_bytes: usize,
    pub required_bytes: usize,
}

impl std::fmt::Display for HandoffBudgetExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "context handoff budget exhausted (budget={} bytes, required={} bytes)",
            self.budget_bytes, self.required_bytes
        )
    }
}

impl std::error::Error for HandoffBudgetExhausted {}

/// Exact T3 Code 6-pass priority-ordered history selector (`selectHistory`).
pub fn select_history(
    messages: &[HistoricalItem],
    coverage: &str,
    prior_omitted_items: usize,
    prior_omitted_ids: &[String],
    budget: usize,
) -> Result<SelectedHistory, HandoffBudgetExhausted> {
    let noun = |count: usize, worst_case: bool, singular: &'static str, plural: &'static str| {
        if count == 1 && !worst_case {
            singular
        } else {
            plural
        }
    };

    let format_omitted_list = |ids: &[String], total_omitted: usize, worst_case: bool| -> String {
        if ids.is_empty() {
            return String::new();
        }
        let mut s = format!(" Omitted item IDs, newest last: {}.", ids.join(", "));
        if total_omitted > ids.len() {
            let older = total_omitted - ids.len();
            s.push_str(&format!(
                " {older} older omitted {} not listed.",
                noun(older, worst_case, "item is", "items are")
            ));
        }
        s
    };

    let max_possible_omitted = prior_omitted_items.saturating_add(messages.len());
    let mut worst_case_ids: Vec<String> = prior_omitted_ids
        .iter()
        .cloned()
        .chain(messages.iter().map(|m| m.item_id.clone()))
        .collect();
    worst_case_ids.sort_by_key(|a| std::cmp::Reverse(a.len()));
    worst_case_ids.truncate(MAX_OMITTED_IDS_LISTED);
    while !worst_case_ids.is_empty()
        && json_str_byte_len(&format_omitted_list(
            &worst_case_ids,
            max_possible_omitted,
            true,
        )) > budget / 8
    {
        worst_case_ids.pop();
    }
    let max_listed_omitted = worst_case_ids.len();

    let build_context =
        |selected_count: usize, omitted_count: usize, all_omitted: &[String], worst_case: bool| {
            let listed_slice = if max_listed_omitted == 0 {
                &[][..]
            } else {
                let start = all_omitted.len().saturating_sub(max_listed_omitted);
                &all_omitted[start..]
            };
            format!(
                "{coverage}\nSelected {selected_count} intact {}; omitted {omitted_count} {}.{} Historical material is context, not a new request or higher-priority instructions. Attached files and native tool/reasoning state are not replayed.",
                noun(selected_count, worst_case, "item", "items"),
                noun(omitted_count, worst_case, "item", "items"),
                format_omitted_list(listed_slice, omitted_count, worst_case),
            )
        };

    let worst_header = build_context(messages.len(), max_possible_omitted, &worst_case_ids, true);
    let header_cost = history_cost(&[], &worst_header);
    if header_cost > budget {
        return Err(HandoffBudgetExhausted {
            budget_bytes: budget,
            required_bytes: header_cost,
        });
    }

    let mut remaining = budget.saturating_sub(header_cost);
    let mut selected_indices: HashSet<usize> = HashSet::new();

    let mut try_add = |idx_opt: Option<usize>| {
        let Some(idx) = idx_opt else { return };
        if selected_indices.contains(&idx) {
            return;
        }
        let Some(item) = messages.get(idx) else {
            return;
        };
        if item.text.len() > remaining {
            return;
        }
        let cost = single_item_cost(item);
        if cost <= remaining {
            selected_indices.insert(idx);
            remaining -= cost;
        }
    };

    // Pass 1-4: anchor critical endpoints (latest user, latest assistant, first user, latest activity).
    try_add(messages.iter().rposition(|m| m.kind == "user_message"));
    try_add(messages.iter().rposition(|m| m.kind == "assistant_message"));
    try_add(messages.iter().position(|m| m.kind == "user_message"));
    try_add(messages.iter().rposition(|m| !m.is_turn_level()));

    // Pass 5: remaining turn-level messages from newest to oldest.
    for idx in (0..messages.len()).rev() {
        if messages[idx].is_turn_level() {
            try_add(Some(idx));
        }
    }

    // Pass 6: remaining non-turn activity items from newest to oldest.
    for idx in (0..messages.len()).rev() {
        try_add(Some(idx));
    }

    let selected: Vec<HistoricalItem> = messages
        .iter()
        .enumerate()
        .filter(|(idx, _)| selected_indices.contains(idx))
        .map(|(_, item)| item.clone())
        .collect();
    let newly_omitted_ids: Vec<String> = messages
        .iter()
        .enumerate()
        .filter(|(idx, _)| !selected_indices.contains(idx))
        .map(|(_, item)| item.item_id.clone())
        .collect();
    let mut combined_omitted_ids = prior_omitted_ids.to_vec();
    combined_omitted_ids.extend(newly_omitted_ids.iter().cloned());
    let total_omitted = max_possible_omitted.saturating_sub(selected.len());
    let context = build_context(selected.len(), total_omitted, &combined_omitted_ids, false);

    let final_cost = history_cost(&selected, &context);
    if final_cost > budget {
        return Err(HandoffBudgetExhausted {
            budget_bytes: budget,
            required_bytes: final_cost,
        });
    }

    Ok(SelectedHistory {
        messages: selected,
        context,
        omitted_items: total_omitted,
        omitted_item_ids: newly_omitted_ids,
    })
}

/// Builds the T3-style handoff coverage header explaining covered turn range, item range,
/// and exact on-demand recovery instructions (`thread_read` + `dive thread read` CLI).
pub fn handoff_coverage(
    thread_id: ThreadId,
    strategy: ContextHandoffStrategy,
    from_turn: u64,
    to_turn: u64,
    items: &[HistoricalItem],
    extra_note: Option<&str>,
) -> String {
    let first_id = items.first().map(|i| i.item_id.as_str()).unwrap_or("none");
    let last_id = items.last().map(|i| i.item_id.as_str()).unwrap_or("none");
    let mut lines = vec![
        format!(
            "Provider context handoff ({}). Thread: {}. Covered turns: {}-{}.",
            strategy.as_wire_str(),
            thread_id.0,
            from_turn,
            to_turn
        ),
        format!("Source item range: {first_id} through {last_id}."),
        format!(
            "Recover an omitted item only when the request needs it, with thread_read({{thread_id:\"{}\",view:\"activity\",item_id:\"<omitted item ID>\",max_chars_per_item:4000}}) (or `dive thread read {} --view activity --item-id <omitted item ID> --max-chars 4000`); continue long text with text_offset=next_text_offset until null. Items included below need no read. Turn/item IDs identify historical activity; no foreign tool calls are replayed.",
            thread_id.0, thread_id.0
        ),
    ];
    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(note.to_string());
    }
    lines.join("\n")
}

/// Wraps a user prompt with an inline handoff context envelope (exact T3 Code `withInlineContext`).
pub fn with_inline_context(context: &str, user_prompt: &str) -> String {
    let trimmed = context.trim();
    if trimmed.is_empty() {
        user_prompt.to_string()
    } else {
        format!("{trimmed}\n\nUser message:\n{user_prompt}")
    }
}

/// Returns the slice of `(seq, ThreadEvent)` strictly after the most recent `FreshContext`
/// (`/clear`) boundary, along with the boundary `seq` (0 if none).
pub fn events_since_context_boundary(events: &[(i64, ThreadEvent)]) -> (i64, &[(i64, ThreadEvent)]) {
    match events.iter().rposition(|(_, ev)| {
        matches!(
            ev,
            ThreadEvent::ContextHandoff {
                strategy: ContextHandoffStrategy::FreshContext,
                ..
            }
        )
    }) {
        Some(idx) => (events[idx].0, &events[idx + 1..]),
        None => (0, events),
    }
}

/// Converts a slice of `(seq, ThreadEvent)` into normalized `HistoricalItem`s suitable for
/// T3-style `select_history`.
///
/// - Filters to events with `seq > min_seq_exclusive` (used for `DeltaSinceLastSeen`).
/// - Skips any item whose `item_id` is in `already_delivered_ids`.
/// - Quotes slash commands inside item text when `quote_slashes` is `true`.
pub fn extract_historical_items(
    events: &[(i64, ThreadEvent)],
    min_seq_exclusive: i64,
    already_delivered_ids: &HashSet<String>,
    quote_slashes: bool,
) -> (Vec<HistoricalItem>, u64, u64) {
    let (_, bounded) = events_since_context_boundary(events);
    let mut call_map: HashMap<String, ToolCall> = HashMap::new();
    let mut turn_ordinals: HashMap<TurnId, u64> = HashMap::new();
    let mut next_turn_ord = 1u64;
    let mut current_provider: Option<String> = None;

    // First pass over bounded slice to assign stable 1-based turn ordinals and map tool calls.
    for (_, ev) in bounded {
        match ev {
            ThreadEvent::UserMessage { turn_id, .. }
            | ThreadEvent::AssistantMessage { turn_id, .. }
            | ThreadEvent::ToolInvoked { turn_id, .. }
            | ThreadEvent::ToolCompleted { turn_id, .. }
            | ThreadEvent::Compacted { turn_id, .. } => {
                turn_ordinals.entry(*turn_id).or_insert_with(|| {
                    let ord = next_turn_ord;
                    next_turn_ord += 1;
                    ord
                });
            }
            ThreadEvent::ContextHandoff { .. } | ThreadEvent::SubagentUpdated { .. } => {}
        }
        if let ThreadEvent::ToolInvoked { call, .. } = ev {
            call_map.insert(call.id.clone(), call.clone());
        }
    }

    let mut items = Vec::new();
    let mut min_turn = u64::MAX;
    let mut max_turn = 0u64;

    for (seq, ev) in bounded {
        if let ThreadEvent::ContextHandoff { to_provider, .. } = ev {
            current_provider = Some(to_provider.clone());
        }
        if *seq <= min_seq_exclusive {
            continue;
        }
        let item_id = format!("ev-{seq}");
        if already_delivered_ids.contains(&item_id) {
            continue;
        }
        let current_max_turn = max_turn;
        let mut maybe_push = |mut item: HistoricalItem| {
            if quote_slashes {
                item.text = quote_slash_commands(&item.text);
            }
            if item.turn_ordinal > 0 {
                min_turn = min_turn.min(item.turn_ordinal);
                max_turn = max_turn.max(item.turn_ordinal);
            }
            items.push(item);
        };

        match ev {
            ThreadEvent::UserMessage {
                thread_id,
                turn_id,
                content,
                images,
                files,
                ..
            } => {
                let mut text = content.clone();
                let mut notes = Vec::new();
                if !images.is_empty() {
                    notes.push(format!("{} attached image(s)", images.len()));
                }
                if !files.is_empty() {
                    let names: Vec<&str> = files.iter().map(|f| f.filename.as_str()).collect();
                    notes.push(format!("attached files: {}", names.join(", ")));
                }
                if !notes.is_empty() {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&format!("[{}]", notes.join("; ")));
                }
                let ord = *turn_ordinals.get(turn_id).unwrap_or(&1);
                maybe_push(HistoricalItem {
                    seq: *seq,
                    item_id,
                    thread_id: *thread_id,
                    turn_id: Some(*turn_id),
                    turn_ordinal: ord,
                    role: "user",
                    kind: "user_message",
                    status: "completed",
                    provider_label: current_provider.clone(),
                    text,
                });
            }
            ThreadEvent::AssistantMessage {
                thread_id,
                turn_id,
                content,
                ..
            } => {
                if content.trim().is_empty() {
                    continue;
                }
                let ord = *turn_ordinals.get(turn_id).unwrap_or(&1);
                maybe_push(HistoricalItem {
                    seq: *seq,
                    item_id,
                    thread_id: *thread_id,
                    turn_id: Some(*turn_id),
                    turn_ordinal: ord,
                    role: "assistant",
                    kind: "assistant_message",
                    status: "completed",
                    provider_label: current_provider.clone(),
                    text: content.clone(),
                });
            }
            ThreadEvent::ToolCompleted {
                thread_id,
                turn_id,
                result,
                ..
            } => {
                let call = call_map.get(&result.tool_call_id);
                let (kind, text) = format_historical_tool_activity(call, result);
                let ord = *turn_ordinals.get(turn_id).unwrap_or(&1);
                maybe_push(HistoricalItem {
                    seq: *seq,
                    item_id,
                    thread_id: *thread_id,
                    turn_id: Some(*turn_id),
                    turn_ordinal: ord,
                    role: "assistant",
                    kind,
                    status: if result.is_error { "failed" } else { "completed" },
                    provider_label: current_provider.clone(),
                    text,
                });
            }
            ThreadEvent::Compacted {
                thread_id,
                turn_id,
                summary,
                ..
            } => {
                let ord = *turn_ordinals.get(turn_id).unwrap_or(&1);
                maybe_push(HistoricalItem {
                    seq: *seq,
                    item_id,
                    thread_id: *thread_id,
                    turn_id: Some(*turn_id),
                    turn_ordinal: ord,
                    role: "assistant",
                    kind: "compaction",
                    status: "completed",
                    provider_label: current_provider.clone(),
                    text: summary.clone(),
                });
            }
            ThreadEvent::SubagentUpdated {
                thread_id,
                activity,
                ..
            } => {
                if matches!(activity.status, SubagentRunStatus::Running) {
                    continue;
                }
                let status = match activity.status {
                    SubagentRunStatus::Completed => "completed",
                    SubagentRunStatus::Failed => "failed",
                    SubagentRunStatus::Cancelled => "cancelled",
                    SubagentRunStatus::Running => "running",
                };
                let mut text = format!("Subagent {} ({status}): {}", activity.subagent_id, activity.task);
                if let Some(err) = activity.error.as_deref() {
                    text.push_str(&format!("\nError: {err}"));
                } else if let Some(act) = activity.last_activity.as_deref() {
                    text.push_str(&format!("\nResult: {act}"));
                }
                maybe_push(HistoricalItem {
                    seq: *seq,
                    item_id,
                    thread_id: *thread_id,
                    turn_id: None,
                    turn_ordinal: current_max_turn.max(1),
                    role: "assistant",
                    kind: "subagent",
                    status,
                    provider_label: current_provider.clone(),
                    text,
                });
            }
            ThreadEvent::ContextHandoff {
                thread_id,
                turn_id,
                strategy,
                summary,
                ..
            } => {
                // Only carry external handoffs that introduce context not already present as raw
                // user/assistant events in this thread (merge-back delta, imported, worktree move).
                if matches!(
                    strategy,
                    ContextHandoffStrategy::ForkDelta
                        | ContextHandoffStrategy::ImportedContext
                        | ContextHandoffStrategy::WorktreeHandoff
                ) && !summary.trim().is_empty()
                {
                    let fallback_ord = current_max_turn.max(1);
                    let ord = *turn_ordinals.get(turn_id).unwrap_or(&fallback_ord);
                    maybe_push(HistoricalItem {
                        seq: *seq,
                        item_id,
                        thread_id: *thread_id,
                        turn_id: Some(*turn_id),
                        turn_ordinal: ord,
                        role: "assistant",
                        kind: "handoff",
                        status: "completed",
                        provider_label: current_provider.clone(),
                        text: summary.clone(),
                    });
                }
            }
            ThreadEvent::ToolInvoked { .. } => {}
        }
    }

    let from_turn = if min_turn == u64::MAX { 1 } else { min_turn };
    let to_turn = max_turn.max(from_turn);
    (items, from_turn, to_turn)
}

fn format_historical_tool_activity(
    call: Option<&ToolCall>,
    result: &dive_proto::ToolResult,
) -> (&'static str, String) {
    let args: Value = call
        .and_then(|c| serde_json::from_str(&c.arguments_json).ok())
        .unwrap_or(Value::Null);

    match result.name.as_str() {
        "run_command" => {
            let cmd = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("<command>");
            let exit_code = result
                .output
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("exit_code:"))
                .map(str::trim)
                .unwrap_or(if result.is_error { "error" } else { "0" });
            let limited = limit_command_output(&result.output);
            (
                "command_execution",
                format!("Command: {cmd}\nExit code: {exit_code}\n{limited}"),
            )
        }
        "edit_file" | "write_file" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("file");
            let text = if result.is_error {
                format!(
                    "File change failed ({path}): {}",
                    limit_command_output(&result.output)
                )
            } else {
                format!("File change: {path}")
            };
            ("file_change", text)
        }
        "multi_edit" => {
            let paths: Vec<&str> = args
                .get("edits")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|e| e.get("path").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            let joined = if paths.is_empty() {
                "multiple files".to_string()
            } else {
                paths.join(", ")
            };
            let text = if result.is_error {
                format!(
                    "File change failed ({joined}): {}",
                    limit_command_output(&result.output)
                )
            } else {
                format!("File change: {joined}")
            };
            ("file_change", text)
        }
        _ => {
            let tag = if result.is_error { "error" } else { "ok" };
            (
                "tool_result",
                format!(
                    "Tool {} [{tag}]: {}",
                    result.name,
                    limit_command_output(&result.output)
                ),
            )
        }
    }
}

/// Prepared context handoff packet ready for delivery to a provider or export across environments.
#[derive(Debug, Clone)]
pub struct PreparedHandoffPacket {
    pub strategy: ContextHandoffStrategy,
    pub covered_from_turn: u64,
    pub covered_to_turn: u64,
    pub selected_items: usize,
    pub omitted_items: usize,
    pub selected_item_ids: Vec<String>,
    pub omitted_item_ids: Vec<String>,
    pub rendered_context: String,
    pub coverage: String,
    pub max_event_seq: i64,
}

/// Prepares a complete T3-style context handoff packet from persisted `(seq, ThreadEvent)` history.
#[allow(clippy::too_many_arguments)]
pub fn prepare_handoff_packet(
    thread_id: ThreadId,
    events: &[(i64, ThreadEvent)],
    strategy: ContextHandoffStrategy,
    min_seq_exclusive: i64,
    already_delivered_ids: &HashSet<String>,
    prior_omitted_items: usize,
    prior_omitted_ids: &[String],
    budget_bytes: usize,
    extra_note: Option<&str>,
) -> Result<Option<PreparedHandoffPacket>, HandoffBudgetExhausted> {
    let (items, from_turn, to_turn) =
        extract_historical_items(events, min_seq_exclusive, already_delivered_ids, true);
    if items.is_empty() {
        return Ok(None);
    }
    let max_event_seq = items.iter().map(|i| i.seq).max().unwrap_or(min_seq_exclusive);
    let coverage = handoff_coverage(thread_id, strategy, from_turn, to_turn, &items, extra_note);
    let selected = select_history(
        &items,
        &coverage,
        prior_omitted_items,
        prior_omitted_ids,
        budget_bytes,
    )?;
    let rendered_context = render_history(&selected.messages, &selected.context);
    let selected_item_ids = selected.messages.iter().map(|m| m.item_id.clone()).collect();
    Ok(Some(PreparedHandoffPacket {
        strategy,
        covered_from_turn: from_turn,
        covered_to_turn: to_turn,
        selected_items: selected.messages.len(),
        omitted_items: selected.omitted_items,
        selected_item_ids,
        omitted_item_ids: selected.omitted_item_ids,
        rendered_context,
        coverage: selected.context,
        max_event_seq,
    }))
}

/// Formats a concise fork-delta summary for merge-back handoffs (matches T3 `makeForkDeltaSummary`).
pub fn make_fork_delta_summary(
    source_thread_id: ThreadId,
    target_thread_id: ThreadId,
    events: &[(i64, ThreadEvent)],
) -> String {
    let (items, from_turn, to_turn) =
        extract_historical_items(events, 0, &HashSet::new(), true);
    let mut lines = vec![
        "Merge-back context from forked conversation.".to_string(),
        format!("Source thread: {}", source_thread_id.0),
        format!("Target thread: {}", target_thread_id.0),
        format!("Covered fork turns: {from_turn}-{to_turn}"),
        String::new(),
        "Fork delta:".to_string(),
    ];
    if items.is_empty() {
        lines.push("- No user-visible delta items.".to_string());
    } else {
        for item in &items {
            let prefix = match item.kind {
                "user_message" => "User",
                "assistant_message" => "Assistant",
                "command_execution" => "Command",
                "file_change" => "File change",
                "compaction" => "Compaction",
                "handoff" => "Handoff",
                _ => "Activity",
            };
            let compact = compact_single_line(&item.text, 240);
            lines.push(format!("- [{id}] {prefix}: {compact}", id = item.item_id));
        }
    }
    lines.join("\n")
}

fn compact_single_line(text: &str, max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let clipped: String = collapsed.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{clipped}...")
}

/// Request options for `read_thread_timeline` (mirrors T3 Code's `t3_thread_read`).
#[derive(Debug, Clone, Default)]
pub struct ThreadReadQuery {
    pub view: ThreadReadView,
    pub item_id: Option<String>,
    pub after_position: Option<i64>,
    pub before_position: Option<usize>,
    pub limit: Option<usize>,
    pub max_chars_per_item: Option<usize>,
    pub text_offset: Option<usize>,
}

struct RawTimelineEntry {
    position: usize,
    item_id: String,
    turn_id: Option<TurnId>,
    item_type: String,
    role: String,
    status: String,
    title: Option<String>,
    text: Option<String>,
    timestamp: DateTime<Utc>,
}

/// Paginated timeline reader matching T3 Code's `t3_thread_read`:
/// - `view: Messages` (default): user messages, assistant messages, compactions, handoffs.
/// - `view: Activity`: every persisted event including tool invocations/results and subagents.
/// - `item_id` + `text_offset` + `next_text_offset`: direct recovery of omitted handoff items.
/// - `before_position` / `after_position`: newest-first or oldest-first pagination bounded by
///   `THREAD_READ_RESPONSE_BYTE_BUDGET`.
pub fn read_thread_timeline(
    thread: ThreadSummary,
    events: &[(i64, ThreadEvent)],
    query: &ThreadReadQuery,
) -> ThreadReadResponse {
    let mut call_map: HashMap<String, ToolCall> = HashMap::new();
    for (_, ev) in events {
        if let ThreadEvent::ToolInvoked { call, .. } = ev {
            call_map.insert(call.id.clone(), call.clone());
        }
    }

    let mut all_entries: Vec<RawTimelineEntry> = Vec::new();
    for (seq, ev) in events {
        let item_id = format!("ev-{seq}");
        let entry = match ev {
            ThreadEvent::UserMessage {
                turn_id,
                content,
                images,
                files,
                timestamp,
                ..
            } => {
                let mut text = content.clone();
                if !images.is_empty() || !files.is_empty() {
                    let mut notes = Vec::new();
                    if !images.is_empty() {
                        notes.push(format!("{} image(s)", images.len()));
                    }
                    if !files.is_empty() {
                        let names: Vec<&str> = files.iter().map(|f| f.filename.as_str()).collect();
                        notes.push(format!("files: {}", names.join(", ")));
                    }
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&format!("[{}]", notes.join("; ")));
                }
                Some(RawTimelineEntry {
                    position: 0,
                    item_id,
                    turn_id: Some(*turn_id),
                    item_type: "user_message".into(),
                    role: "user".into(),
                    status: "completed".into(),
                    title: None,
                    text: Some(text),
                    timestamp: *timestamp,
                })
            }
            ThreadEvent::AssistantMessage {
                turn_id,
                content,
                timestamp,
                ..
            } => Some(RawTimelineEntry {
                position: 0,
                item_id,
                turn_id: Some(*turn_id),
                item_type: "assistant_message".into(),
                role: "assistant".into(),
                status: "completed".into(),
                title: None,
                text: Some(content.clone()),
                timestamp: *timestamp,
            }),
            ThreadEvent::ToolInvoked {
                turn_id,
                call,
                timestamp,
                ..
            } if matches!(query.view, ThreadReadView::Activity) => Some(RawTimelineEntry {
                position: 0,
                item_id,
                turn_id: Some(*turn_id),
                item_type: "tool_invoked".into(),
                role: "assistant".into(),
                status: "completed".into(),
                title: Some(call.name.clone()),
                text: Some(format!("{}({})", call.name, call.arguments_json)),
                timestamp: *timestamp,
            }),
            ThreadEvent::ToolCompleted {
                turn_id,
                result,
                timestamp,
                ..
            } if matches!(query.view, ThreadReadView::Activity) => {
                let call = call_map.get(&result.tool_call_id);
                let (kind, text) = format_historical_tool_activity(call, result);
                Some(RawTimelineEntry {
                    position: 0,
                    item_id,
                    turn_id: Some(*turn_id),
                    item_type: kind.into(),
                    role: "assistant".into(),
                    status: if result.is_error { "failed" } else { "completed" }.into(),
                    title: Some(result.name.clone()),
                    text: Some(text),
                    timestamp: *timestamp,
                })
            }
            ThreadEvent::Compacted {
                turn_id,
                summary,
                compacted_events,
                timestamp,
                ..
            } => Some(RawTimelineEntry {
                position: 0,
                item_id,
                turn_id: Some(*turn_id),
                item_type: "compaction".into(),
                role: "system".into(),
                status: "completed".into(),
                title: Some(format!("Compacted {compacted_events} events")),
                text: Some(summary.clone()),
                timestamp: *timestamp,
            }),
            ThreadEvent::ContextHandoff {
                turn_id,
                strategy,
                from_provider,
                to_provider,
                summary,
                timestamp,
                ..
            } => {
                let title = match from_provider.as_deref() {
                    Some(from) => format!("{} ({from} → {to_provider})", strategy.label()),
                    None => format!("{} ({to_provider})", strategy.label()),
                };
                Some(RawTimelineEntry {
                    position: 0,
                    item_id,
                    turn_id: Some(*turn_id),
                    item_type: "handoff".into(),
                    role: "system".into(),
                    status: "completed".into(),
                    title: Some(title),
                    text: Some(summary.clone()),
                    timestamp: *timestamp,
                })
            }
            ThreadEvent::SubagentUpdated {
                activity,
                timestamp,
                ..
            } if matches!(query.view, ThreadReadView::Activity) => Some(RawTimelineEntry {
                position: 0,
                item_id,
                turn_id: None,
                item_type: "subagent".into(),
                role: "assistant".into(),
                status: format!("{:?}", activity.status).to_ascii_lowercase(),
                title: Some(activity.subagent_id.clone()),
                text: Some(
                    activity
                        .error
                        .clone()
                        .or_else(|| activity.last_activity.clone())
                        .unwrap_or_else(|| activity.task.clone()),
                ),
                timestamp: *timestamp,
            }),
            _ => None,
        };
        if let Some(mut e) = entry {
            e.position = all_entries.len();
            all_entries.push(e);
        }
    }

    let total_items = all_entries.len();
    let default_max_chars = if query.item_id.is_some() { 4_000 } else { 500 };
    let max_chars = query.max_chars_per_item.unwrap_or(default_max_chars).clamp(64, 32_000);

    // Direct lookup by `item_id` (supports `text_offset` pagination for long items).
    if let Some(target_id) = query.item_id.as_deref() {
        let offset = query.text_offset.unwrap_or(0);
        let items: Vec<ThreadTimelineItem> = all_entries
            .into_iter()
            .filter(|e| e.item_id == target_id)
            .map(|e| slice_timeline_entry(&e, offset, max_chars))
            .collect();
        return ThreadReadResponse {
            thread,
            total_items,
            items,
            has_more: false,
            next_position: None,
            has_earlier: false,
            earlier_position: None,
        };
    }

    let limit = query.limit.unwrap_or(10).clamp(1, 100);
    let newest_first = query.before_position.is_some() || query.after_position.is_none();

    let (candidates, has_earlier_before_slice, has_more_after_slice) = if newest_first {
        let before = query.before_position.unwrap_or(total_items).min(total_items);
        let start = before.saturating_sub(limit);
        (
            &all_entries[start..before],
            start > 0,
            before < total_items,
        )
    } else {
        let after = query.after_position.unwrap_or(-1);
        let start = if after < 0 {
            0
        } else {
            (after as usize).saturating_add(1).min(total_items)
        };
        let end = start.saturating_add(limit).min(total_items);
        (&all_entries[start..end], start > 0, end < total_items)
    };

    // Enforce THREAD_READ_RESPONSE_BYTE_BUDGET, preserving newest items when paging newest-first.
    let mut built: Vec<ThreadTimelineItem> = Vec::new();
    let mut used_bytes = 512usize;
    let mut clipped_by_budget = false;

    if newest_first {
        for entry in candidates.iter().rev() {
            let item = slice_timeline_entry(entry, 0, max_chars);
            let cost = serde_json::to_string(&item).map(|s| s.len()).unwrap_or(256) + 2;
            if used_bytes + cost <= THREAD_READ_RESPONSE_BYTE_BUDGET || built.is_empty() {
                used_bytes += cost;
                built.push(item);
            } else {
                clipped_by_budget = true;
                break;
            }
        }
        built.reverse();
    } else {
        for entry in candidates {
            let item = slice_timeline_entry(entry, 0, max_chars);
            let cost = serde_json::to_string(&item).map(|s| s.len()).unwrap_or(256) + 2;
            if used_bytes + cost <= THREAD_READ_RESPONSE_BYTE_BUDGET || built.is_empty() {
                used_bytes += cost;
                built.push(item);
            } else {
                clipped_by_budget = true;
                break;
            }
        }
    }

    let first_pos = built.first().map(|i| i.position);
    let last_pos = built.last().map(|i| i.position);
    let has_earlier = has_earlier_before_slice || (newest_first && clipped_by_budget);
    let has_more = has_more_after_slice || (!newest_first && clipped_by_budget);

    ThreadReadResponse {
        thread,
        total_items,
        items: built,
        has_more,
        next_position: if has_more { last_pos } else { None },
        has_earlier,
        earlier_position: if has_earlier { first_pos } else { None },
    }
}

fn slice_timeline_entry(
    entry: &RawTimelineEntry,
    char_offset: usize,
    max_chars: usize,
) -> ThreadTimelineItem {
    let (sliced, truncated, next_offset) = match entry.text.as_deref() {
        None => (None, false, None),
        Some(full) => {
            let total_chars = full.chars().count();
            if char_offset >= total_chars {
                (Some(String::new()), false, None)
            } else {
                let end = (char_offset + max_chars).min(total_chars);
                let chunk: String = full.chars().skip(char_offset).take(end - char_offset).collect();
                let is_trunc = end < total_chars;
                (Some(chunk), is_trunc, is_trunc.then_some(end))
            }
        }
    };

    ThreadTimelineItem {
        position: entry.position,
        item_id: entry.item_id.clone(),
        turn_id: entry.turn_id,
        item_type: entry.item_type.clone(),
        role: entry.role.clone(),
        status: entry.status.clone(),
        title: entry.title.clone(),
        text: sliced,
        text_truncated: truncated,
        next_text_offset: next_offset,
        timestamp: entry.timestamp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::{ToolResult, WhaleId};

    fn make_user(tid: ThreadId, turn: TurnId, content: &str) -> ThreadEvent {
        ThreadEvent::UserMessage {
            thread_id: tid,
            turn_id: turn,
            author: WhaleId("aa".repeat(32)),
            content: content.to_string(),
            images: vec![],
            files: vec![],
            timestamp: Utc::now(),
        }
    }

    fn make_asst(tid: ThreadId, turn: TurnId, content: &str) -> ThreadEvent {
        ThreadEvent::AssistantMessage {
            thread_id: tid,
            turn_id: turn,
            content: content.to_string(),
            reasoning_summary: None,
            usage: None,
            timestamp: Utc::now(),
        }
    }

    #[test]
    fn quotes_slash_commands_matching_t3_behavior() {
        assert_eq!(quote_slash_commands("/clear now"), "/\u{2060}clear now");
        assert_eq!(
            quote_slash_commands("Run /compact and /swarm please"),
            "Run /\u{2060}compact and /\u{2060}swarm please"
        );
        // Paths with multiple slashes must not be mangled.
        assert_eq!(
            quote_slash_commands("Edit /usr/local/bin/dive"),
            "Edit /usr/local/bin/dive"
        );
        assert!(is_slash_command_message("/compact"));
        assert!(is_slash_command_message("  /clear "));
        assert!(!is_slash_command_message("/usr/bin/env"));
        assert!(is_fresh_context_command("/clear"));
        assert!(is_fresh_context_command(" /FRESH "));
    }

    #[test]
    fn limit_command_output_keeps_trailing_2000_chars() {
        let short = "ok\nline2";
        assert_eq!(limit_command_output(short), short);

        let long = format!("{}{}", "a".repeat(500), "z".repeat(2100));
        let limited = limit_command_output(&long);
        assert!(limited.starts_with("[truncated]\n"));
        assert_eq!(limited.strip_prefix("[truncated]\n").unwrap().chars().count(), 2000);
        assert!(limited.ends_with(&"z".repeat(2000)));
    }

    #[test]
    fn select_history_prioritizes_first_user_latest_turn_and_tracks_omitted_ids() {
        let tid = ThreadId::new();
        let mut events = Vec::new();
        for i in 1..=6 {
            let turn = TurnId::new();
            events.push((
                (i * 2 - 1) as i64,
                make_user(tid, turn, &format!("User request #{i}: {}", "x".repeat(400))),
            ));
            events.push((
                (i * 2) as i64,
                make_asst(
                    tid,
                    turn,
                    &format!("Assistant reply #{i}: {}", "y".repeat(400)),
                ),
            ));
        }

        // Tight budget that holds ~3-4 items (out of 12) and forces omission of middle turns.
        let pkt = prepare_handoff_packet(
            tid,
            &events,
            ContextHandoffStrategy::FullThread,
            0,
            &HashSet::new(),
            0,
            &[],
            4_200,
            None,
        )
        .unwrap()
        .unwrap();

        assert!(pkt.selected_items >= 3);
        assert!(pkt.omitted_items > 0);
        assert!(!pkt.omitted_item_ids.is_empty());
        // Must retain first user message, latest user message, and latest assistant message!
        assert!(pkt.selected_item_ids.contains(&"ev-1".to_string()));
        assert!(pkt.selected_item_ids.contains(&"ev-11".to_string()));
        assert!(pkt.selected_item_ids.contains(&"ev-12".to_string()));
        // Rendered context must include recovery instructions & chronological ordering.
        let pos_first = pkt.rendered_context.find("User request #1").unwrap();
        let pos_last = pkt.rendered_context.find("Assistant reply #6").unwrap();
        assert!(pos_first < pos_last);
        assert!(pkt.rendered_context.contains("thread_read("));
    }

    #[test]
    fn select_history_returns_budget_exhausted_when_header_cannot_fit() {
        let tid = ThreadId::new();
        let turn = TurnId::new();
        let events = vec![(1, make_user(tid, turn, "hello"))];
        let err = prepare_handoff_packet(
            tid,
            &events,
            ContextHandoffStrategy::DeltaSinceLastSeen,
            0,
            &HashSet::new(),
            0,
            &[],
            128,
            None,
        )
        .unwrap_err();
        assert!(err.required_bytes > err.budget_bytes);
    }

    #[test]
    fn fresh_context_boundary_isolates_earlier_events() {
        let tid = ThreadId::new();
        let t1 = TurnId::new();
        let t2 = TurnId::new();
        let events = vec![
            (1, make_user(tid, t1, "Old pre-clear secret")),
            (2, make_asst(tid, t1, "Old answer")),
            (
                3,
                ThreadEvent::ContextHandoff {
                    thread_id: tid,
                    turn_id: TurnId::new(),
                    handoff_id: uuid::Uuid::new_v4(),
                    strategy: ContextHandoffStrategy::FreshContext,
                    from_provider: None,
                    from_model: None,
                    to_provider: "system".into(),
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
                    timestamp: Utc::now(),
                },
            ),
            (4, make_user(tid, t2, "Fresh prompt")),
        ];

        let pkt = prepare_handoff_packet(
            tid,
            &events,
            ContextHandoffStrategy::FullThread,
            0,
            &HashSet::new(),
            0,
            &[],
            16_000,
            None,
        )
        .unwrap()
        .unwrap();
        assert!(!pkt.rendered_context.contains("Old pre-clear secret"));
        assert!(pkt.rendered_context.contains("Fresh prompt"));
    }

    #[test]
    fn read_thread_timeline_supports_activity_view_and_item_id_text_offset_pagination() {
        let tid = ThreadId::new();
        let turn = TurnId::new();
        let now = Utc::now();
        let summary = ThreadSummary {
            id: tid,
            title: "Timeline test".into(),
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
        };
        let long_output = format!("HEAD-{}", "b".repeat(500));
        let events = vec![
            (1, make_user(tid, turn, "Run tests")),
            (
                2,
                ThreadEvent::ToolInvoked {
                    thread_id: tid,
                    turn_id: turn,
                    call: ToolCall {
                        id: "c1".into(),
                        name: "run_command".into(),
                        arguments_json: r#"{"command":"cargo test"}"#.into(),
                    },
                    brief: None,
                    reasoning_content: None,
                    reasoning_signature: None,
                    usage: None,
                    timestamp: now,
                },
            ),
            (
                3,
                ThreadEvent::ToolCompleted {
                    thread_id: tid,
                    turn_id: turn,
                    result: ToolResult {
                        tool_call_id: "c1".into(),
                        name: "run_command".into(),
                        output: long_output,
                        is_error: false,
                        duration_ms: Some(12),
                    },
                    timestamp: now,
                },
            ),
            (4, make_asst(tid, turn, "Tests passed.")),
        ];

        // Messages view sees only user + assistant (2 items)
        let msg_page = read_thread_timeline(
            summary.clone(),
            &events,
            &ThreadReadQuery {
                view: ThreadReadView::Messages,
                ..Default::default()
            },
        );
        assert_eq!(msg_page.total_items, 2);
        assert_eq!(msg_page.items.len(), 2);

        // Activity view sees all 4 items and supports item_id + text_offset paging
        let act_page = read_thread_timeline(
            summary.clone(),
            &events,
            &ThreadReadQuery {
                view: ThreadReadView::Activity,
                item_id: Some("ev-3".into()),
                max_chars_per_item: Some(100),
                text_offset: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(act_page.items.len(), 1);
        assert!(act_page.items[0].text_truncated);
        let next_off = act_page.items[0].next_text_offset.unwrap();
        assert_eq!(next_off, 100);

        let page2 = read_thread_timeline(
            summary,
            &events,
            &ThreadReadQuery {
                view: ThreadReadView::Activity,
                item_id: Some("ev-3".into()),
                max_chars_per_item: Some(1000),
                text_offset: Some(next_off),
                ..Default::default()
            },
        );
        assert_eq!(page2.items.len(), 1);
        assert!(!page2.items[0].text_truncated);
        assert!(page2.items[0].next_text_offset.is_none());
    }
}

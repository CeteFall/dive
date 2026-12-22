use dive_llm::ToolSchema;
use dive_proto::{ContextHandoffStrategy, InferenceMessage, ModelRole, ThreadEvent, ToolCall, TurnId};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Number of most recent tool results preserved verbatim before Pass 2 head+tail pruning.
const RECENT_TOOL_RESULTS_VERBATIM: usize = 4;

/// Default auto-compaction threshold (% of effective message budget), aligned with mainstream
/// coding harnesses (80% trigger leaves 20% headroom for generation and tool outputs).
pub const COMPACTION_TRIGGER_PCT: usize = 80;

/// Maximum number of recent completed tool-step batches carried across a mid-turn
/// `ThreadEvent::Compacted` boundary so the model keeps immediate working context.
const MID_TURN_HOT_TAIL_MAX_BATCHES: usize = 3;

/// Computes the hard-ceiling % relative to `trigger_pct` at which cooldown / low-yield guards
/// are bypassed so compaction always runs before per-step truncation or context overflow.
pub fn hard_compaction_override_pct(trigger_pct: usize) -> usize {
    trigger_pct.saturating_add(10).min(95)
}

/// Scales the carried mid-turn hot-tail budget proportionally to the model's effective message
/// budget (10%, clamped to `[2_000, 32_000]` tokens) so small local models aren't choked and
/// large-context models retain rich immediate working state across compaction.
fn hot_tail_token_budget(budget_tokens: usize) -> usize {
    (budget_tokens / 10).clamp(2_000, 32_000)
}

/// Character cap for oversized already-written file-body arguments in Pass 2 / hot-tail folding.
fn write_arg_fold_chars(hot_tail_tokens: usize) -> usize {
    (hot_tail_tokens / 2).clamp(1_000, 4_000)
}

pub const COMPACTION_SYSTEM_PROMPT: &str = "\
You are compacting an ongoing software-engineering conversation so the assistant can continue seamlessly without losing critical context.
Produce a concise, high-signal structured summary in Markdown with these exact sections:
1. **Goal & Constraints**: User objective and explicit requirements.
2. **Files Read / Modified**: Exact file paths and key changes made.
3. **Key Findings & Commands**: Important errors, test results, architectural facts, and command outcomes.
4. **Open Items / Next Steps**: Anything unfinished or agreed upon next.
Be terse, factual, and preserve exact file paths, symbol names, and error messages. Do not include filler.";

/// Context window fallback lookup by model name (delegates to shared `dive-proto` heuristic).
pub fn model_context_window(model: &str) -> usize {
    dive_proto::default_model_context_window(model) as usize
}

/// Computes the message token budget after reserving output/reasoning space, system prompt, and
/// tool JSON schemas.
pub fn effective_message_budget(
    context_window: usize,
    system_prompt: &str,
    tool_schemas: &BTreeMap<String, ToolSchema>,
) -> usize {
    let output_reserve = (context_window / 5).min(65_536);
    let system_tokens = estimate_text_tokens(system_prompt) + 16;
    let tools_tokens = estimate_tool_schemas_tokens(tool_schemas);
    let overhead = output_reserve + system_tokens + tools_tokens;
    let min_floor = (context_window / 4).min(1024);
    context_window.saturating_sub(overhead).max(min_floor)
}

/// Calibrates our local token estimator against real `usage.prompt_tokens` returned by the
/// model provider on previous steps.
#[derive(Debug, Clone, Copy)]
pub struct TokenCalibrator {
    ratio: f64,
}

impl Default for TokenCalibrator {
    fn default() -> Self {
        Self { ratio: 1.0 }
    }
}

impl TokenCalibrator {
    pub fn observe(&mut self, estimated_prompt_tokens: usize, actual_prompt_tokens: u64) {
        if estimated_prompt_tokens < 64 || actual_prompt_tokens == 0 {
            return;
        }
        let sample = (actual_prompt_tokens as f64 / estimated_prompt_tokens as f64).clamp(0.6, 2.2);
        self.ratio = (self.ratio * 0.65 + sample * 0.35).clamp(0.7, 1.8);
    }

    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// Scales a raw budget down when the provider consistently charges more tokens than estimated.
    pub fn adjusted_budget(&self, raw_budget: usize) -> usize {
        if self.ratio <= 1.02 {
            raw_budget
        } else {
            ((raw_budget as f64) / self.ratio).round().max(128.0) as usize
        }
    }
}

/// Estimates token count separating ASCII (~4 bytes/token) from non-ASCII / CJK (~1.1 tokens/char).
pub fn estimate_text_tokens(text: &str) -> usize {
    let mut ascii_bytes = 0usize;
    let mut non_ascii_chars = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    ascii_bytes.div_ceil(4) + (non_ascii_chars * 11).div_ceil(10)
}

pub fn estimate_tool_schemas_tokens(schemas: &BTreeMap<String, ToolSchema>) -> usize {
    schemas
        .values()
        .map(|s| {
            let params_len = serde_json::to_string(&s.parameters)
                .map(|j| j.len())
                .unwrap_or(64);
            estimate_text_tokens(&s.name)
                + estimate_text_tokens(&s.description)
                + params_len.div_ceil(4)
                + 16
        })
        .sum()
}

pub fn estimate_message_tokens(msg: &InferenceMessage) -> usize {
    let mut tokens = estimate_text_tokens(&msg.content) + 8;
    if let Some(rc) = &msg.reasoning_content {
        tokens += estimate_text_tokens(rc);
    }
    for tc in &msg.tool_calls {
        tokens += estimate_text_tokens(&tc.name) + estimate_text_tokens(&tc.arguments_json) + 12;
    }
    for img in &msg.images {
        // High-res screenshots typically cost ~2k–3k vision tokens.
        tokens += 2048 + img.data_base64.len() / 1024;
    }
    for file in &msg.files {
        let approx_bytes = if file.size_bytes > 0 {
            file.size_bytes as usize
        } else {
            file.data_base64.len() * 3 / 4
        };
        if file.is_text_like() {
            // Text files inline at ~4 chars/token (capped at inline limit).
            tokens += (approx_bytes.min(200_000) / 4).max(64) + 32;
        } else {
            // PDFs and binary documents via Files API or document blocks.
            tokens += (approx_bytes / 128).clamp(2048, 32_768);
        }
    }
    tokens
}

pub fn estimate_messages_tokens(msgs: &[InferenceMessage]) -> usize {
    msgs.iter().map(estimate_message_tokens).sum()
}

/// Slice of events starting after the latest `FreshContext` (`/clear`) boundary, or at the
/// latest `ThreadEvent::Compacted` checkpoint after that boundary (if any).
pub fn active_event_window(events: &[ThreadEvent]) -> &[ThreadEvent] {
    let after_fresh = match events.iter().rposition(|ev| {
        matches!(
            ev,
            ThreadEvent::ContextHandoff {
                strategy: ContextHandoffStrategy::FreshContext,
                ..
            }
        )
    }) {
        Some(idx) => &events[idx + 1..],
        None => events,
    };
    match after_fresh
        .iter()
        .rposition(|ev| matches!(ev, ThreadEvent::Compacted { .. }))
    {
        Some(idx) => &after_fresh[idx..],
        None => after_fresh,
    }
}

/// Returns whether the pre-turn history should be persisted into a `ThreadEvent::Compacted`
/// checkpoint before appending the next user turn.
pub fn should_persist_compaction(
    history: &[ThreadEvent],
    next_user_content: &str,
    next_user_images: usize,
    next_user_files: usize,
    budget_tokens: usize,
    trigger_pct: usize,
) -> Option<usize> {
    let window = active_event_window(history);
    // Require at least one non-Compacted event in the active window worth summarizing.
    let compactable_count = window
        .iter()
        .filter(|e| !matches!(e, ThreadEvent::Compacted { .. }))
        .count();
    if compactable_count < 2 {
        return None;
    }
    let raw_msgs = map_events_to_raw_messages(window, TurnId::new());
    let next_est = estimate_text_tokens(next_user_content)
        + next_user_images * 2048
        + next_user_files * 4096
        + 16;
    let total = estimate_messages_tokens(&raw_msgs) + next_est;
    let pct = trigger_pct.clamp(50, 95);
    let threshold = budget_tokens.saturating_mul(pct) / 100;
    (total >= threshold).then_some(compactable_count)
}

/// Returns whether a long single-turn execution should persist a mid-turn `ThreadEvent::Compacted`
/// checkpoint before sending the next step request, avoiding per-step truncation and KV-cache churn.
pub fn should_persist_mid_turn_compaction(
    history: &[ThreadEvent],
    current_turn_id: TurnId,
    step_budget: usize,
    soft_cap_tokens: Option<usize>,
    trigger_pct: usize,
) -> Option<(usize, u64)> {
    let window = active_event_window(history);
    let compactable_count = window
        .iter()
        .filter(|e| !matches!(e, ThreadEvent::Compacted { .. }))
        .count();
    if compactable_count < 8 {
        return None;
    }
    let pct = trigger_pct.clamp(50, 95);
    let raw_msgs = build_active_messages(history, current_turn_id, step_budget);
    let estimated = estimate_messages_tokens(&raw_msgs);
    let pct_threshold = step_budget.saturating_mul(pct) / 100;
    let threshold = match soft_cap_tokens {
        Some(cap) => pct_threshold.min(cap),
        None => pct_threshold,
    };
    if estimated < threshold {
        return None;
    }

    // Prevent back-to-back low-yield compactions right after an earlier checkpoint: unless we
    // are approaching the hard context ceiling, require substantial new history beyond the
    // previous summary + carried hot tail before invalidating the KV cache again.
    let hard_override = step_budget.saturating_mul(hard_compaction_override_pct(pct)) / 100;
    if estimated < hard_override
        && matches!(window.first(), Some(ThreadEvent::Compacted { .. }))
        && window.len() > 1
    {
        let new_only_msgs = map_events_to_raw_messages(&window[1..], current_turn_id);
        let new_tokens = estimate_messages_tokens(&new_only_msgs);
        if new_tokens < threshold / 3 {
            return None;
        }
    }

    Some((compactable_count, estimated as u64))
}

/// Builds a compact transcript of events to feed into the tool-less compaction summarizer.
pub fn render_events_for_compaction(events: &[ThreadEvent], max_chars: usize) -> String {
    let window = active_event_window(events);
    let mut lines = Vec::new();
    for ev in window {
        match ev {
            ThreadEvent::Compacted { summary, .. } => {
                lines.push(format!("PREVIOUS SUMMARY:\n{summary}"));
            }
            ThreadEvent::UserMessage { content, files, .. } => {
                let mut line = format!("USER: {}", truncate_head_tail(content, 600, "trimmed"));
                if !files.is_empty() {
                    let names: Vec<&str> = files.iter().map(|f| f.filename.as_str()).collect();
                    line.push_str(&format!(" [attached files: {}]", names.join(", ")));
                }
                lines.push(line);
            }
            ThreadEvent::AssistantMessage { content, .. } => {
                lines.push(format!(
                    "ASSISTANT: {}",
                    truncate_head_tail(content, 600, "trimmed")
                ));
            }
            ThreadEvent::ToolInvoked { call, .. } => {
                lines.push(format!(
                    "TOOL CALL {}({})",
                    call.name,
                    truncate_head_tail(&call.arguments_json, 240, "args")
                ));
            }
            ThreadEvent::ToolCompleted { result, .. } => {
                let tag = if result.is_error { "ERROR" } else { "OK" };
                lines.push(format!(
                    "TOOL RESULT {} [{}]: {}",
                    result.name,
                    tag,
                    truncate_head_tail(&result.output, 360, "output")
                ));
            }
            ThreadEvent::SubagentUpdated { .. } => {}
            ThreadEvent::ContextHandoff {
                strategy, summary, ..
            } => {
                if matches!(
                    strategy,
                    ContextHandoffStrategy::ForkDelta
                        | ContextHandoffStrategy::ImportedContext
                        | ContextHandoffStrategy::WorktreeHandoff
                ) && !summary.trim().is_empty()
                {
                    lines.push(format!(
                        "CONTEXT HANDOFF ({}): {}",
                        strategy.label(),
                        truncate_head_tail(summary, 600, "trimmed")
                    ));
                }
            }
        }
    }
    let joined = lines.join("\n\n");
    truncate_head_tail(&joined, max_chars, "earlier transcript omitted")
}

/// Deterministic working-set summary fallback used if the LLM summarization call fails.
pub fn build_deterministic_compaction_summary(events: &[ThreadEvent]) -> String {
    let window = active_event_window(events);
    let mut prev_summary: Option<&str> = None;
    let mut user_goals: Vec<String> = Vec::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut modified_seen: HashSet<String> = HashSet::new();
    let mut read_files: Vec<String> = Vec::new();
    let mut read_seen: HashSet<String> = HashSet::new();
    let mut commands: Vec<String> = Vec::new();
    let mut last_assistant: Option<String> = None;

    for ev in window {
        match ev {
            ThreadEvent::Compacted { summary, .. } => prev_summary = Some(summary.as_str()),
            ThreadEvent::UserMessage { content, .. } => {
                let first = content.trim();
                if !first.is_empty() {
                    user_goals.push(truncate_head_tail(first, 240, "trimmed"));
                }
            }
            ThreadEvent::ToolInvoked { call, .. } => {
                let args: Value = serde_json::from_str(&call.arguments_json).unwrap_or(Value::Null);
                match call.name.as_str() {
                    "edit_file" | "write_file" => {
                        if let Some(p) = args.get("path").and_then(Value::as_str)
                            && modified_seen.insert(p.to_string())
                        {
                            modified_files.push(p.to_string());
                        }
                    }
                    "multi_edit" => {
                        if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                            for item in edits {
                                if let Some(p) = item.get("path").and_then(Value::as_str)
                                    && modified_seen.insert(p.to_string())
                                {
                                    modified_files.push(p.to_string());
                                }
                            }
                        }
                    }
                    "read_file" => {
                        if let Some(p) = args.get("path").and_then(Value::as_str)
                            && read_seen.insert(p.to_string())
                        {
                            read_files.push(p.to_string());
                        }
                    }
                    "run_command" => {
                        if let Some(cmd) = args.get("command").and_then(Value::as_str) {
                            commands.push(truncate_head_tail(cmd, 120, "cmd"));
                        }
                    }
                    _ => {}
                }
            }
            ThreadEvent::AssistantMessage { content, .. } => {
                let t = content.trim();
                if !t.is_empty() {
                    last_assistant = Some(truncate_head_tail(t, 400, "trimmed"));
                }
            }
            ThreadEvent::ToolCompleted { .. }
            | ThreadEvent::SubagentUpdated { .. }
            | ThreadEvent::ContextHandoff { .. } => {}
        }
    }

    let mut sections = Vec::new();
    if let Some(prev) = prev_summary {
        sections.push(format!(
            "Prior summary:\n{}",
            truncate_head_tail(prev, 800, "trimmed")
        ));
    }
    if !user_goals.is_empty() {
        let recent: Vec<String> = user_goals.into_iter().rev().take(3).rev().collect();
        sections.push(format!("User requests:\n- {}", recent.join("\n- ")));
    }
    if !modified_files.is_empty() {
        let sample: Vec<String> = modified_files.into_iter().take(24).collect();
        sections.push(format!("Files modified: {}", sample.join(", ")));
    }
    if !read_files.is_empty() {
        let sample: Vec<String> = read_files.into_iter().take(16).collect();
        sections.push(format!("Files inspected: {}", sample.join(", ")));
    }
    if !commands.is_empty() {
        let recent: Vec<String> = commands.into_iter().rev().take(8).rev().collect();
        sections.push(format!("Recent commands:\n- {}", recent.join("\n- ")));
    }
    if let Some(asst) = last_assistant {
        sections.push(format!("Latest assistant conclusion:\n{asst}"));
    }
    if sections.is_empty() {
        "Earlier conversation context was compacted to fit the model context window.".into()
    } else {
        sections.join("\n\n")
    }
}

/// Detects whether an LLM-produced compaction summary was truncated (via provider `finish_reason`
/// or structural incompleteness such as an empty summary or unbalanced fenced code block).
pub fn is_truncated_summary(summary: &str, finish_reason: Option<&str>) -> bool {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return true;
    }
    if let Some(reason) = finish_reason
        && matches!(
            reason.to_ascii_lowercase().as_str(),
            "length" | "max_tokens" | "max_output_tokens"
        )
    {
        return true;
    }
    // Unbalanced code fences indicate a hard output cutoff mid-block.
    let fence_count = trimmed
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    fence_count % 2 == 1
}

/// Produces the final persisted compaction summary, automatically augmenting truncated or empty
/// LLM outputs with the deterministic working-set snapshot so context is preserved cleanly.
pub fn finalize_compaction_summary(
    llm_summary: Option<&str>,
    finish_reason: Option<&str>,
    history: &[ThreadEvent],
) -> String {
    let trimmed = llm_summary.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return build_deterministic_compaction_summary(history);
    }
    if is_truncated_summary(trimmed, finish_reason) {
        let snapshot = build_deterministic_compaction_summary(history);
        return format!("{trimmed}\n\n## Deterministic State Snapshot\n{snapshot}");
    }
    trimmed.to_string()
}

/// Extract unique `@session:<id_or_hex_prefix>` references from text (works both with
/// whitespace separation and adjacent to CJK/punctuation).
pub fn extract_session_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = b"@session:";
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let start = i + needle.len();
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_hexdigit() || bytes[end] == b'-')
                && end - start < 36
            {
                end += 1;
            }
            let raw = lower[start..end].trim_end_matches('-');
            if raw.len() >= 6 && seen.insert(raw.to_string()) {
                out.push(raw.to_string());
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// Converts persisted Thread events into protocol-safe, budget-bounded messages:
/// - Starts from the latest `ThreadEvent::Compacted` checkpoint (frozen prefix for cache hits).
/// - Injects any resolved `@session:<id>` context blocks cleanly as `ModelRole::System`.
/// - Tags multi-whale authors only when >1 distinct author participates in the thread.
/// - Preserves `reasoning_content` within the active turn; strips old reasoning.
/// - Repairs orphaned `ToolInvoked` entries with synthetic error tool results (`is_error: true`).
/// - Propagates `ToolResult.is_error` onto `InferenceMessage`.
/// - Keeps raw base64 images only on the latest 2 user turns.
/// - Deduplicates superseded reads/listings, head+tail prunes older tool outputs (including within
///   the active turn), and enforces the hard invariant `estimate_messages_tokens <= budget_tokens`.
pub fn events_to_messages(
    events: &[ThreadEvent],
    current_turn_id: TurnId,
    budget_tokens: usize,
) -> Vec<InferenceMessage> {
    events_to_messages_with_refs(events, current_turn_id, &[], budget_tokens)
}

pub fn events_to_messages_with_refs(
    events: &[ThreadEvent],
    current_turn_id: TurnId,
    referenced_sessions: &[String],
    budget_tokens: usize,
) -> Vec<InferenceMessage> {
    let active_msgs = build_active_messages(events, current_turn_id, budget_tokens);
    let mut out = Vec::with_capacity(referenced_sessions.len() + active_msgs.len());
    for block in referenced_sessions {
        out.push(InferenceMessage::text(ModelRole::System, block.clone()));
    }
    out.extend(active_msgs);
    fit_messages_to_budget(out, budget_tokens)
}

/// Builds the active-window messages starting at the latest `ThreadEvent::Compacted` checkpoint.
/// For mid-turn compactions (where the events immediately preceding `Compacted` belong to the same
/// turn's tool loop), preserves a deterministic hot tail of the most recent completed tool-step
/// batches right after the summary + continuation anchor so the model retains exact working state
/// without breaking KV-cache prefix stability across subsequent steps.
fn build_active_messages(
    events: &[ThreadEvent],
    current_turn_id: TurnId,
    budget_tokens: usize,
) -> Vec<InferenceMessage> {
    let bounded = match events.iter().rposition(|ev| {
        matches!(
            ev,
            ThreadEvent::ContextHandoff {
                strategy: ContextHandoffStrategy::FreshContext,
                ..
            }
        )
    }) {
        Some(idx) => &events[idx + 1..],
        None => events,
    };
    let Some(compacted_idx) = bounded
        .iter()
        .rposition(|ev| matches!(ev, ThreadEvent::Compacted { .. }))
    else {
        return map_events_to_raw_messages(bounded, current_turn_id);
    };

    let hot_tail = extract_mid_turn_hot_tail(bounded, compacted_idx, current_turn_id, budget_tokens);
    let mut post_msgs = map_events_to_raw_messages(&bounded[compacted_idx..], current_turn_id);
    if hot_tail.is_empty() {
        return post_msgs;
    }

    // Insert the carried hot tail immediately after `[System(Compacted), User(Continue...)]`
    // (or after the leading System message if a real post-compaction UserMessage already starts
    // a new turn — note `extract_mid_turn_hot_tail` only activates when `Compacted` happened
    // mid-turn on the same `turn_id`).
    let insert_at = post_msgs
        .iter()
        .position(|m| m.role == ModelRole::User)
        .map(|u_idx| u_idx + 1)
        .unwrap_or_else(|| {
            post_msgs
                .iter()
                .position(|m| m.role != ModelRole::System)
                .unwrap_or(post_msgs.len())
        });
    post_msgs.splice(insert_at..insert_at, hot_tail);
    post_msgs
}

/// Deterministically folds oversized file-body arguments on already-executed `write_file`,
/// `edit_file`, and `multi_edit` tool calls while preserving valid JSON and exact file paths.
/// Only called at compaction boundaries (hot tail) or during over-budget Pass 2 pruning so
/// normal in-budget KV-cache prefixes are never mutated.
fn compact_oversized_tool_call_args(call: &mut ToolCall, max_field_chars: usize) {
    if call.arguments_json.len() <= max_field_chars + 256 {
        return;
    }
    match call.name.as_str() {
        "write_file" => {
            let Ok(mut v) = serde_json::from_str::<Value>(&call.arguments_json) else {
                return;
            };
            if let Some(content) = v.get("content").and_then(Value::as_str)
                && content.chars().count() > max_field_chars
            {
                let folded = truncate_head_tail(
                    content,
                    max_field_chars,
                    "omitted written file body already on disk",
                );
                v["content"] = Value::String(folded);
                if let Ok(serialized) = serde_json::to_string(&v) {
                    call.arguments_json = serialized;
                }
            }
        }
        "edit_file" => {
            let Ok(mut v) = serde_json::from_str::<Value>(&call.arguments_json) else {
                return;
            };
            let half = (max_field_chars / 2).max(256);
            let mut changed = false;
            for key in ["old_string", "new_string"] {
                if let Some(s) = v.get(key).and_then(Value::as_str)
                    && s.chars().count() > half
                {
                    v[key] = Value::String(truncate_head_tail(
                        s,
                        half,
                        "omitted edit payload already applied",
                    ));
                    changed = true;
                }
            }
            if changed && let Ok(serialized) = serde_json::to_string(&v) {
                call.arguments_json = serialized;
            }
        }
        "multi_edit" => {
            let Ok(mut v) = serde_json::from_str::<Value>(&call.arguments_json) else {
                return;
            };
            let half = (max_field_chars / 2).max(256);
            let mut changed = false;
            if let Some(edits) = v.get_mut("edits").and_then(Value::as_array_mut) {
                for item in edits {
                    for key in ["old_string", "new_string"] {
                        if let Some(s) = item.get(key).and_then(Value::as_str)
                            && s.chars().count() > half
                        {
                            item[key] = Value::String(truncate_head_tail(
                                s,
                                half,
                                "omitted edit payload already applied",
                            ));
                            changed = true;
                        }
                    }
                }
            }
            if changed && let Ok(serialized) = serde_json::to_string(&v) {
                call.arguments_json = serialized;
            }
        }
        _ => {}
    }
}

/// Extracts up to `MID_TURN_HOT_TAIL_MAX_BATCHES` complete tool-call/result batches immediately
/// preceding a mid-turn `ThreadEvent::Compacted` event, scaled proportionally to `budget_tokens`.
fn extract_mid_turn_hot_tail(
    events: &[ThreadEvent],
    compacted_idx: usize,
    current_turn_id: TurnId,
    budget_tokens: usize,
) -> Vec<InferenceMessage> {
    let ThreadEvent::Compacted {
        turn_id: compact_turn_id,
        ..
    } = events[compacted_idx]
    else {
        return Vec::new();
    };
    if compacted_idx == 0 {
        return Vec::new();
    }

    // Walk backwards from `compacted_idx` while staying strictly inside the same turn's tool loop
    // (stop at any prior `Compacted`, `UserMessage`, `AssistantMessage`, or different `turn_id`).
    let mut start = compacted_idx;
    while start > 0 {
        match &events[start - 1] {
            ThreadEvent::ToolInvoked { turn_id, .. }
            | ThreadEvent::ToolCompleted { turn_id, .. }
                if *turn_id == compact_turn_id =>
            {
                start -= 1;
            }
            _ => break,
        }
    }
    if start == compacted_idx {
        return Vec::new();
    }

    // Only keep pre-compaction hot tail when `Compacted` actually belongs to the active turn
    // (or wasn't superseded by a subsequent user turn in the post-compaction slice).
    if events[compacted_idx + 1..]
        .iter()
        .any(|e| matches!(e, ThreadEvent::UserMessage { .. }))
    {
        return Vec::new();
    }

    let mut pre_msgs = map_events_to_raw_messages(&events[start..compacted_idx], current_turn_id);
    // Remove the synthetic continuation anchor that `map_events_to_raw_messages` adds when there
    // is no `UserMessage` in the slice.
    pre_msgs.retain(|m| m.role != ModelRole::User);

    // Deterministically normalize carried hot-tail messages scaled to `budget_tokens` so a single
    // giant write_file payload or verbose tool output cannot bloat the post-compaction baseline:
    // - Strip verbose pre-compaction reasoning text & signature (keeping empty `Some("")` for DeepSeek).
    // - Fold oversized write_file/edit_file/multi_edit payloads already applied on disk.
    // - Cap individual hot-tail tool outputs proportionally.
    let hot_tail_budget = hot_tail_token_budget(budget_tokens);
    let max_write_chars = write_arg_fold_chars(hot_tail_budget);
    let max_tool_output_chars = (hot_tail_budget * 4 / 3).clamp(1_500, 12_000);
    for msg in &mut pre_msgs {
        if msg.role == ModelRole::Assistant {
            if msg.reasoning_content.is_some() {
                msg.reasoning_content = Some(String::new());
            }
            msg.reasoning_signature = None;
            for tc in &mut msg.tool_calls {
                compact_oversized_tool_call_args(tc, max_write_chars);
            }
        } else if msg.role == ModelRole::Tool && msg.content.chars().count() > max_tool_output_chars
        {
            msg.content = truncate_head_tail(
                &msg.content,
                max_tool_output_chars,
                "trimmed hot-tail tool output",
            );
        }
    }

    let ranges = find_tool_step_ranges(&pre_msgs);
    if ranges.is_empty() {
        return Vec::new();
    }

    let mut selected_ranges: Vec<(usize, usize)> = Vec::new();
    let mut used_tokens = 0usize;
    let mut out = Vec::new();
    for &(s, e) in ranges.iter().rev().take(MID_TURN_HOT_TAIL_MAX_BATCHES) {
        let step_tokens = estimate_messages_tokens(&pre_msgs[s..e]);
        if !selected_ranges.is_empty() && used_tokens + step_tokens > hot_tail_budget {
            break;
        }
        if selected_ranges.is_empty() && step_tokens > hot_tail_budget {
            // Still preserve the single most recent step with bounded tool outputs so the model
            // always sees the immediate result it was acting on.
            out.extend_from_slice(&pre_msgs[s..e]);
            break;
        }
        used_tokens += step_tokens;
        selected_ranges.push((s, e));
    }
    if out.is_empty() {
        selected_ranges.reverse();
        for (s, e) in selected_ranges {
            out.extend_from_slice(&pre_msgs[s..e]);
        }
    }
    remap_hot_tail_tool_call_ids(&mut out, compacted_idx);
    out
}

/// Deterministically remaps `tool_call_id`s inside a carried mid-turn hot tail so both
/// `Assistant.tool_calls[].id` and matching `Tool.tool_call_id` use fresh, collision-free IDs
/// (`<= 40` ASCII `[a-zA-Z0-9_-]` chars, valid for both Anthropic and OpenAI APIs).
///
/// This prevents stateful reasoning gateways/proxies that cache `thinking` blocks by `tool_use_id`
/// from silently re-injecting stripped pre-compaction reasoning tokens back into the compacted
/// prompt, while remaining 100% deterministic across subsequent steps for KV-cache prefix hits.
fn remap_hot_tail_tool_call_ids(msgs: &mut [InferenceMessage], compacted_idx: usize) {
    let mut id_map: HashMap<String, String> = HashMap::new();
    let mut seq = 0usize;
    for msg in msgs.iter_mut() {
        if msg.role == ModelRole::Assistant {
            for tc in &mut msg.tool_calls {
                let remapped = id_map
                    .entry(tc.id.clone())
                    .or_insert_with(|| {
                        let prefix = format!("c{compacted_idx}_{seq}_");
                        seq += 1;
                        let sanitized: String = tc
                            .id
                            .chars()
                            .map(|c| {
                                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                    c
                                } else {
                                    '_'
                                }
                            })
                            .collect();
                        let max_tail = 40usize.saturating_sub(prefix.len());
                        let tail = if sanitized.len() > max_tail {
                            &sanitized[sanitized.len() - max_tail..]
                        } else {
                            &sanitized
                        };
                        format!("{prefix}{tail}")
                    })
                    .clone();
                tc.id = remapped;
            }
        } else if msg.role == ModelRole::Tool
            && let Some(orig) = msg.tool_call_id.as_deref()
            && let Some(remapped) = id_map.get(orig)
        {
            msg.tool_call_id = Some(remapped.clone());
        }
    }
}

const SWARM_COORDINATOR_REMINDER: &str = "\
<system-reminder>\n\
Swarm mode is active for this request. Coordinate parallel `subagent` workers where the task decomposes cleanly:\n\
- `subagent` workers share the same local workspace directory on disk with an isolated context window, so edits made in `mode: \"workspace\"` are immediately visible to you and sibling workers.\n\
- Inspect the workspace and establish shared interfaces first, then emit independent `subagent` calls together in the same step so they run concurrently (pass disjoint `files` ownership for concurrent `workspace` edits, or `run_in_background: true` when continuing on the main thread).\n\
- Give each worker a self-contained brief with clear scope, interface expectations, and verification criteria, then integrate and verify end-to-end before replying.\n\
</system-reminder>";

/// Expands a leading or trailing standalone `/swarm` slash command in a user message into a swarm
/// coordinator directive for inference while leaving the stored `ThreadEvent::UserMessage` clean for UI display.
pub fn expand_swarm_command(content: &str) -> Cow<'_, str> {
    fn is_swarm_token(tok: &str) -> bool {
        tok.strip_prefix('/')
            .or_else(|| tok.strip_prefix('／'))
            .is_some_and(|rest| rest.eq_ignore_ascii_case("swarm"))
    }

    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Cow::Borrowed(content);
    }

    // Check leading standalone `/swarm` token.
    let first_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let first_tok = &trimmed[..first_end];
    if is_swarm_token(first_tok) {
        let task = trimmed[first_end..].trim();
        return if task.is_empty() {
            Cow::Owned(format!(
                "Switch to Swarm Coordinator mode for this thread and parallelize the remaining work using `subagent` workers.\n\n{SWARM_COORDINATOR_REMINDER}"
            ))
        } else {
            Cow::Owned(format!("{task}\n\n{SWARM_COORDINATOR_REMINDER}"))
        };
    }

    // Check trailing standalone `/swarm` token (e.g. "<task> /swarm").
    let last_start = trimmed
        .rfind(char::is_whitespace)
        .map(|i| i + trimmed[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let last_tok = &trimmed[last_start..];
    if last_start > 0 && is_swarm_token(last_tok) {
        let task = trimmed[..last_start].trim_end();
        return Cow::Owned(format!("{task}\n\n{SWARM_COORDINATOR_REMINDER}"));
    }

    Cow::Borrowed(content)
}

fn map_events_to_raw_messages(
    window: &[ThreadEvent],
    current_turn_id: TurnId,
) -> Vec<InferenceMessage> {
    let distinct_authors: HashSet<&str> = window
        .iter()
        .filter_map(|e| match e {
            ThreadEvent::UserMessage { author, .. } => Some(author.0.as_str()),
            _ => None,
        })
        .collect();
    let multi_author = distinct_authors.len() > 1;

    let mut out: Vec<InferenceMessage> = Vec::new();
    let mut pending_calls: Vec<ToolCall> = Vec::new();
    let mut pending_brief: Option<String> = None;
    let mut pending_reasoning: Option<String> = None;
    let mut pending_signature: Option<String> = None;
    let mut pending_turn: Option<TurnId> = None;
    let mut awaiting_tool_ids: Vec<String> = Vec::new();

    let close_orphans = |out: &mut Vec<InferenceMessage>, awaiting: &mut Vec<String>| {
        for missing_id in awaiting.drain(..) {
            out.push(InferenceMessage::tool_result(
                missing_id,
                "[interrupted: tool execution did not complete]",
                true,
            ));
        }
    };

    let flush_calls = |out: &mut Vec<InferenceMessage>,
                       pending: &mut Vec<ToolCall>,
                       brief: &mut Option<String>,
                       reasoning: &mut Option<String>,
                       signature: &mut Option<String>,
                       p_turn: &mut Option<TurnId>,
                       awaiting: &mut Vec<String>| {
        if !pending.is_empty() {
            close_orphans(out, awaiting);
            let keep_reasoning = *p_turn == Some(current_turn_id);
            let (rc, sig) = if keep_reasoning {
                (Some(reasoning.take().unwrap_or_default()), signature.take())
            } else {
                reasoning.take();
                signature.take();
                (None, None)
            };
            let calls = std::mem::take(pending);
            awaiting.extend(calls.iter().map(|c| c.id.clone()));
            out.push(InferenceMessage {
                role: ModelRole::Assistant,
                content: brief.take().unwrap_or_default(),
                images: vec![],
                files: vec![],
                reasoning_content: rc,
                reasoning_signature: sig,
                tool_call_id: None,
                tool_calls: calls,
                is_error: false,
            });
            *p_turn = None;
        }
    };

    for ev in window {
        match ev {
            ThreadEvent::Compacted { summary, .. } => {
                flush_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_brief,
                    &mut pending_reasoning,
                    &mut pending_signature,
                    &mut pending_turn,
                    &mut awaiting_tool_ids,
                );
                close_orphans(&mut out, &mut awaiting_tool_ids);
                out.push(InferenceMessage::text(
                    ModelRole::System,
                    format!("[Compacted conversation summary]\n{summary}"),
                ));
            }
            ThreadEvent::ToolInvoked {
                turn_id,
                call,
                brief,
                reasoning_content,
                reasoning_signature,
                ..
            } => {
                if pending_turn.is_some() && pending_turn != Some(*turn_id) {
                    flush_calls(
                        &mut out,
                        &mut pending_calls,
                        &mut pending_brief,
                        &mut pending_reasoning,
                        &mut pending_signature,
                        &mut pending_turn,
                        &mut awaiting_tool_ids,
                    );
                }
                pending_turn = Some(*turn_id);
                if pending_brief.is_none() && brief.is_some() {
                    pending_brief = brief.clone();
                }
                if pending_reasoning.is_none() && reasoning_content.is_some() {
                    pending_reasoning = reasoning_content.clone();
                }
                if pending_signature.is_none() && reasoning_signature.is_some() {
                    pending_signature = reasoning_signature.clone();
                }
                pending_calls.push(call.clone());
            }
            ThreadEvent::ToolCompleted { result, .. } => {
                flush_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_brief,
                    &mut pending_reasoning,
                    &mut pending_signature,
                    &mut pending_turn,
                    &mut awaiting_tool_ids,
                );
                if let Some(pos) = awaiting_tool_ids
                    .iter()
                    .position(|id| id == &result.tool_call_id)
                {
                    awaiting_tool_ids.remove(pos);
                    out.push(InferenceMessage::tool_result(
                        result.tool_call_id.clone(),
                        result.output.clone(),
                        result.is_error,
                    ));
                }
            }
            ThreadEvent::UserMessage {
                author,
                content,
                images,
                files,
                ..
            } => {
                flush_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_brief,
                    &mut pending_reasoning,
                    &mut pending_signature,
                    &mut pending_turn,
                    &mut awaiting_tool_ids,
                );
                close_orphans(&mut out, &mut awaiting_tool_ids);
                let expanded = expand_swarm_command(content);
                let text = if multi_author {
                    format!("[from {}]\n{}", author.0, expanded)
                } else {
                    expanded.into_owned()
                };
                out.push(InferenceMessage {
                    role: ModelRole::User,
                    content: text,
                    images: images.clone(),
                    files: files.clone(),
                    reasoning_content: None,
                    reasoning_signature: None,
                    tool_call_id: None,
                    tool_calls: vec![],
                    is_error: false,
                });
            }
            ThreadEvent::AssistantMessage { content, .. } => {
                flush_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_brief,
                    &mut pending_reasoning,
                    &mut pending_signature,
                    &mut pending_turn,
                    &mut awaiting_tool_ids,
                );
                close_orphans(&mut out, &mut awaiting_tool_ids);
                out.push(InferenceMessage::text(
                    ModelRole::Assistant,
                    content.clone(),
                ));
            }
            ThreadEvent::SubagentUpdated { .. } => {}
            ThreadEvent::ContextHandoff {
                strategy,
                reason,
                summary,
                ..
            } => {
                // When crossing a provider or model-family boundary, strip reasoning blocks and
                // encrypted signatures from earlier assistant messages so foreign thinking formats
                // (e.g. DeepSeek reasoning vs GPT/Astra/Claude thinking) are never replayed to an
                // incompatible backend.
                let is_cross_boundary = matches!(
                    strategy,
                    ContextHandoffStrategy::FullThread
                        | ContextHandoffStrategy::DeltaSinceLastSeen
                        | ContextHandoffStrategy::RecoveryFallback
                ) && reason.as_deref() != Some("model_switch");
                if is_cross_boundary {
                    flush_calls(
                        &mut out,
                        &mut pending_calls,
                        &mut pending_brief,
                        &mut pending_reasoning,
                        &mut pending_signature,
                        &mut pending_turn,
                        &mut awaiting_tool_ids,
                    );
                    for msg in &mut out {
                        if msg.role == ModelRole::Assistant {
                            msg.reasoning_content = None;
                            msg.reasoning_signature = None;
                        }
                    }
                }
                // Inject external context handoffs (merge-back delta, cross-machine import,
                // worktree move) as System context so Dive Core receives them immediately.
                // Provider/recovery handoffs covering events already present in SQLite are
                // not duplicated because Dive Core replays the raw SQLite events directly.
                if matches!(
                    strategy,
                    ContextHandoffStrategy::ForkDelta
                        | ContextHandoffStrategy::ImportedContext
                        | ContextHandoffStrategy::WorktreeHandoff
                ) && !summary.trim().is_empty()
                {
                    flush_calls(
                        &mut out,
                        &mut pending_calls,
                        &mut pending_brief,
                        &mut pending_reasoning,
                        &mut pending_signature,
                        &mut pending_turn,
                        &mut awaiting_tool_ids,
                    );
                    close_orphans(&mut out, &mut awaiting_tool_ids);
                    out.push(InferenceMessage::text(
                        ModelRole::System,
                        format!("[{}]\n{summary}", strategy.label()),
                    ));
                }
            }
        }
    }
    flush_calls(
        &mut out,
        &mut pending_calls,
        &mut pending_brief,
        &mut pending_reasoning,
        &mut pending_signature,
        &mut pending_turn,
        &mut awaiting_tool_ids,
    );
    close_orphans(&mut out, &mut awaiting_tool_ids);

    // Mid-turn compaction starts the active window at `ThreadEvent::Compacted` (System role) with
    // no subsequent `UserMessage`. Insert a clean User continuation anchor so strict OpenAI/Anthropic
    // endpoints always see a valid user turn following the compacted state.
    if !out.is_empty() && !out.iter().any(|m| m.role == ModelRole::User) {
        let insert_at = out
            .iter()
            .position(|m| m.role != ModelRole::System)
            .unwrap_or(out.len());
        out.insert(
            insert_at,
            InferenceMessage::text(
                ModelRole::User,
                "Continue working toward the user's goal based on the compacted summary above.",
            ),
        );
    }

    // Strip raw base64 images and files from older turns (keep only the latest 2 user turns).
    let mut seen_user_turns = 0usize;
    for msg in out.iter_mut().rev() {
        if msg.role == ModelRole::User {
            seen_user_turns += 1;
            if seen_user_turns > 2 {
                if !msg.images.is_empty() {
                    let n = msg.images.len();
                    msg.images.clear();
                    let note = format!(
                        "[attached {n} earlier image{}]",
                        if n == 1 { "" } else { "s" }
                    );
                    if msg.content.trim().is_empty() {
                        msg.content = note;
                    } else {
                        msg.content = format!("{}\n{note}", msg.content);
                    }
                }
                if !msg.files.is_empty() {
                    let names: Vec<String> = msg.files.iter().map(|f| f.filename.clone()).collect();
                    let n = names.len();
                    msg.files.clear();
                    let note = format!(
                        "[attached {n} earlier file{}: {}]",
                        if n == 1 { "" } else { "s" },
                        names.join(", ")
                    );
                    if msg.content.trim().is_empty() {
                        msg.content = note;
                    } else {
                        msg.content = format!("{}\n{note}", msg.content);
                    }
                }
            }
        }
    }

    out
}

#[derive(Debug, Clone)]
struct ToolCallMeta {
    name: String,
    path: String,
    exact_key: String,
}

fn extract_tool_call_meta(call: &ToolCall) -> Option<ToolCallMeta> {
    let args: Value = serde_json::from_str(&call.arguments_json).ok()?;
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    let norm_path = path.trim_start_matches("./").to_string();
    match call.name.as_str() {
        "read_file" if !norm_path.is_empty() => {
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(0);
            Some(ToolCallMeta {
                name: call.name.clone(),
                exact_key: format!("{norm_path}:{offset}:{limit}"),
                path: norm_path,
            })
        }
        "edit_file" | "write_file" if !norm_path.is_empty() => Some(ToolCallMeta {
            name: call.name.clone(),
            exact_key: norm_path.clone(),
            path: norm_path,
        }),
        "list_dir" | "find_files" => {
            let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
            Some(ToolCallMeta {
                name: call.name.clone(),
                exact_key: format!("{norm_path}:{pattern}"),
                path: if norm_path.is_empty() {
                    ".".into()
                } else {
                    norm_path
                },
            })
        }
        _ => None,
    }
}

/// Replaces superseded `read_file`/`list_dir`/`find_files` results (duplicate reads or reads
/// invalidated by a subsequent `edit_file`/`write_file` on the same path) with concise pointers.
fn deduplicate_superseded_tool_results(msgs: &mut [InferenceMessage]) {
    let mut call_meta: HashMap<String, ToolCallMeta> = HashMap::new();
    for msg in msgs.iter() {
        if msg.role == ModelRole::Assistant {
            for tc in &msg.tool_calls {
                if let Some(meta) = extract_tool_call_meta(tc) {
                    call_meta.insert(tc.id.clone(), meta);
                }
            }
        }
    }
    if call_meta.is_empty() {
        return;
    }

    let mut seen_exact: HashSet<(String, String)> = HashSet::new();
    let mut modified_paths: HashSet<String> = HashSet::new();

    for msg in msgs.iter_mut().rev() {
        if msg.role != ModelRole::Tool {
            continue;
        }
        let Some(id) = msg.tool_call_id.as_deref() else {
            continue;
        };
        let Some(meta) = call_meta.get(id) else {
            continue;
        };
        match meta.name.as_str() {
            "edit_file" | "write_file" => {
                if !msg.is_error {
                    modified_paths.insert(meta.path.clone());
                }
            }
            "read_file" => {
                if modified_paths.contains(&meta.path) {
                    msg.content = format!(
                        "[superseded: {} was modified later in this conversation]",
                        meta.path
                    );
                } else if !seen_exact.insert((meta.name.clone(), meta.exact_key.clone())) {
                    msg.content = format!("[superseded: {} was read again later]", meta.path);
                }
            }
            "list_dir" | "find_files"
                if !seen_exact.insert((meta.name.clone(), meta.exact_key.clone())) =>
            {
                msg.content = format!(
                    "[superseded: {} on {} was run again later]",
                    meta.name, meta.path
                );
            }
            _ => {}
        }
    }
}

/// UTF-8 safe head + tail truncation that preserves both headers and trailing errors/summaries.
pub fn truncate_head_tail(s: &str, max_chars: usize, label: &str) -> String {
    let total_chars = s.chars().count();
    if total_chars <= max_chars || max_chars < 24 {
        if total_chars <= max_chars {
            return s.to_string();
        }
        return s.chars().take(max_chars).collect();
    }
    let head_len = (max_chars * 3) / 5;
    let tail_len = max_chars.saturating_sub(head_len);
    let head: String = s.chars().take(head_len).collect();
    let tail: String = s
        .chars()
        .skip(total_chars.saturating_sub(tail_len))
        .collect();
    format!("{head}\n... [{label}: {} bytes] ...\n{tail}", s.len())
}

/// Multi-pass budget enforcer with a hard post-condition `estimate_messages_tokens <= budget_tokens`.
pub fn fit_messages_to_budget(
    mut msgs: Vec<InferenceMessage>,
    budget_tokens: usize,
) -> Vec<InferenceMessage> {
    if estimate_messages_tokens(&msgs) <= budget_tokens {
        return msgs;
    }

    // Pass 1: semantic deduplication & stale read invalidation across the whole active window.
    deduplicate_superseded_tool_results(&mut msgs);
    if estimate_messages_tokens(&msgs) <= budget_tokens {
        return msgs;
    }

    // Pass 2: head+tail compact verbose tool outputs and oversized file-write arguments older
    // than the latest K verbatim tool results (this also compacts earlier steps inside a long
    // active turn without touching the newest working steps).
    let tool_indices: Vec<usize> = msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == ModelRole::Tool)
        .map(|(i, _)| i)
        .collect();
    let protect_count = tool_indices.len().min(RECENT_TOOL_RESULTS_VERBATIM);
    let prune_upto = tool_indices.len().saturating_sub(protect_count);
    let protected_from = tool_indices.get(prune_upto).copied().unwrap_or(msgs.len());
    for &idx in &tool_indices[..prune_upto] {
        if msgs[idx].content.chars().count() > 420 {
            msgs[idx].content =
                truncate_head_tail(&msgs[idx].content, 320, "compacted earlier tool output");
        }
    }
    let fold_chars = write_arg_fold_chars(hot_tail_token_budget(budget_tokens));
    for msg in &mut msgs[..protected_from] {
        if msg.role == ModelRole::Assistant {
            for tc in &mut msg.tool_calls {
                compact_oversized_tool_call_args(tc, fold_chars);
            }
        }
    }
    if estimate_messages_tokens(&msgs) <= budget_tokens {
        return msgs;
    }

    // Pass 3: drop oldest turns on User boundaries (never splitting tool_calls/tool_result pairs,
    // never injecting fake User placeholders — uses ModelRole::System instead).
    let mut system_msgs: Vec<InferenceMessage> = Vec::new();
    let mut turn_slices: Vec<Vec<InferenceMessage>> = Vec::new();
    for m in msgs {
        if m.role == ModelRole::System && turn_slices.is_empty() {
            system_msgs.push(m);
        } else if m.role == ModelRole::User || turn_slices.is_empty() {
            turn_slices.push(vec![m]);
        } else {
            turn_slices.last_mut().unwrap().push(m);
        }
    }

    let mut result = if turn_slices.len() > 1 {
        let last_turn = turn_slices.pop().unwrap();
        let sys_cost = estimate_messages_tokens(&system_msgs);
        let note_msg = InferenceMessage::text(
            ModelRole::System,
            "[Earlier conversation turns omitted to fit context window]",
        );
        let mut used =
            sys_cost + estimate_messages_tokens(&last_turn) + estimate_message_tokens(&note_msg);
        let mut kept_older: Vec<Vec<InferenceMessage>> = Vec::new();
        for turn in turn_slices.into_iter().rev() {
            let cost = estimate_messages_tokens(&turn);
            if used + cost <= budget_tokens {
                used += cost;
                kept_older.push(turn);
            } else {
                break;
            }
        }
        kept_older.reverse();

        let mut out = system_msgs;
        out.push(note_msg);
        for t in kept_older {
            out.extend(t);
        }
        out.extend(last_turn);
        out
    } else {
        let mut out = system_msgs;
        for t in turn_slices {
            out.extend(t);
        }
        out
    };

    if estimate_messages_tokens(&result) <= budget_tokens {
        return result;
    }

    // Pass 4: Hard budget invariant enforcement (handles giant single turns or tiny model windows).
    enforce_hard_budget(&mut result, budget_tokens);
    result
}

/// Guarantees `estimate_messages_tokens(msgs) <= budget_tokens` without ever breaking
/// `tool_calls` / `tool_result` protocol pairing or blinding the model on its newest tool output.
fn enforce_hard_budget(msgs: &mut Vec<InferenceMessage>, budget_tokens: usize) {
    // Protect the newest tool step (Assistant[tool_calls] + its Tool results) from premature
    // truncation so the model is never blinded on the tool call it just executed.
    let newest_step_start = find_tool_step_ranges(msgs)
        .last()
        .map(|&(start, _)| start)
        .unwrap_or(msgs.len());

    // 4a. Shrink older tool outputs (strictly BEFORE the newest tool step) while keeping the
    // newest tool step verbatim.
    for target_chars in [600usize, 160, 64] {
        for idx in 0..newest_step_start {
            if estimate_messages_tokens(msgs) <= budget_tokens {
                return;
            }
            if msgs[idx].role == ModelRole::Tool && msgs[idx].content.chars().count() > target_chars
            {
                msgs[idx].content =
                    truncate_head_tail(&msgs[idx].content, target_chars, "truncated");
            }
        }
    }

    // 4b. Drop oldest complete (Assistant[tool_calls] + matching Tool*) groups while keeping the
    // newest tool step intact. This frees large write_file/edit_file assistant arguments without
    // crushing the brand-new tool output the model just requested.
    let mut dropped_step = false;
    while estimate_messages_tokens(msgs) > budget_tokens {
        let step_ranges: Vec<(usize, usize)> = find_tool_step_ranges(msgs);
        if step_ranges.len() <= 1 {
            break;
        }
        let (start, end) = step_ranges[0];
        msgs.drain(start..end);
        dropped_step = true;
    }
    if dropped_step {
        let insert_at = msgs
            .iter()
            .position(|m| m.role != ModelRole::System)
            .unwrap_or(0);
        msgs.insert(
            insert_at,
            InferenceMessage::text(
                ModelRole::System,
                "[Earlier tool steps in this turn omitted to fit context window]",
            ),
        );
    }

    if estimate_messages_tokens(msgs) <= budget_tokens {
        return;
    }

    // 4c. Last-resort: only if even the single remaining newest tool step exceeds the entire
    // budget, shrink its tool outputs gently from 2000 chars downward.
    for target_chars in [2000usize, 600, 160, 64] {
        for idx in 0..msgs.len() {
            if estimate_messages_tokens(msgs) <= budget_tokens {
                return;
            }
            if msgs[idx].role == ModelRole::Tool && msgs[idx].content.chars().count() > target_chars
            {
                msgs[idx].content =
                    truncate_head_tail(&msgs[idx].content, target_chars, "truncated");
            }
        }
    }

    if estimate_messages_tokens(msgs) <= budget_tokens {
        return;
    }

    // 4c. Last-resort truncation of oversized individual message contents (largest first)
    // and dropping images if even a single message exceeds the budget.
    for _ in 0..8 {
        let cur = estimate_messages_tokens(msgs);
        if cur <= budget_tokens {
            return;
        }
        let excess = cur - budget_tokens;
        // Drop raw images/files first if still over budget.
        if let Some(m) = msgs.iter_mut().find(|m| !m.images.is_empty()) {
            let n = m.images.len();
            m.images.clear();
            m.content
                .push_str(&format!("\n[omitted {n} image(s) to fit context window]"));
            continue;
        }
        if let Some(m) = msgs.iter_mut().find(|m| !m.files.is_empty()) {
            let names: Vec<String> = m.files.iter().map(|f| f.filename.clone()).collect();
            let n = names.len();
            m.files.clear();
            m.content.push_str(&format!(
                "\n[omitted {n} file(s) to fit context window: {}]",
                names.join(", ")
            ));
            continue;
        }
        // Strip reasoning_content & signature on non-final messages if present.
        if let Some(m) = msgs
            .iter_mut()
            .find(|m| m.reasoning_content.as_ref().is_some_and(|r| !r.is_empty()))
        {
            m.reasoning_content = Some(String::new());
            m.reasoning_signature = None;
            continue;
        }
        // Shrink the largest message's content proportionally.
        let Some((idx, _)) = msgs.iter().enumerate().max_by_key(|(_, m)| m.content.len()) else {
            break;
        };
        let len_chars = msgs[idx].content.chars().count();
        if len_chars <= 32 {
            break;
        }
        let cut_chars = (excess * 3).max(len_chars / 3);
        let new_chars = len_chars.saturating_sub(cut_chars).max(24);
        msgs[idx].content = truncate_head_tail(&msgs[idx].content, new_chars, "truncated");
    }
}

fn find_tool_step_ranges(msgs: &[InferenceMessage]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < msgs.len() {
        if msgs[i].role == ModelRole::Assistant && !msgs[i].tool_calls.is_empty() {
            let start = i;
            i += 1;
            while i < msgs.len() && msgs[i].role == ModelRole::Tool {
                i += 1;
            }
            ranges.push((start, i));
        } else {
            i += 1;
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use dive_proto::{ThreadId, ToolResult, WhaleId};

    fn dummy_user(tid: ThreadId, turn_id: TurnId, text: &str) -> ThreadEvent {
        ThreadEvent::UserMessage {
            thread_id: tid,
            turn_id,
            author: WhaleId("w1".into()),
            content: text.into(),
            images: vec![],
            files: vec![],
            timestamp: Utc::now(),
        }
    }

    fn dummy_tool_pair(
        tid: ThreadId,
        turn_id: TurnId,
        id: &str,
        name: &str,
        args: &str,
        out: &str,
    ) -> [ThreadEvent; 2] {
        [
            ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id,
                call: ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments_json: args.into(),
                },
                brief: None,
                reasoning_content: Some("long verbose reasoning trace ".repeat(20)),
                reasoning_signature: Some("sig-pre-compaction".into()),
                usage: None,
                timestamp: Utc::now(),
            },
            ThreadEvent::ToolCompleted {
                thread_id: tid,
                turn_id,
                result: ToolResult {
                    tool_call_id: id.into(),
                    name: name.into(),
                    output: out.into(),
                    is_error: false,
                    duration_ms: None,
                },
                timestamp: Utc::now(),
            },
        ]
    }

    #[test]
    fn finalize_compaction_summary_augments_truncated_llm_output() {
        let tid = ThreadId::new();
        let turn_id = TurnId::new();
        let mut history = vec![dummy_user(tid, turn_id, "Refactor the HTTP router")];
        for i in 0..8 {
            history.extend(dummy_tool_pair(
                tid,
                turn_id,
                &format!("c{i}"),
                "multi_edit",
                r#"{"edits":[{"path":"src/router.rs","old_string":"a","new_string":"b"}]}"#,
                "ok",
            ));
        }
        // Provider signalled token-limit truncation (`finish_reason: "length"`).
        let truncated = "# Summary\n- Updated `src/router.rs`";
        let out = finalize_compaction_summary(Some(truncated), Some("length"), &history);
        assert!(out.contains("Deterministic State Snapshot"));
        assert!(out.contains("src/router.rs"));

        // Unbalanced code fence also triggers deterministic fallback even without finish_reason.
        let unclosed = "# Summary\n```rust\nfn route() {";
        let out_fence = finalize_compaction_summary(Some(unclosed), Some("stop"), &history);
        assert!(out_fence.contains("Deterministic State Snapshot"));

        // Complete summaries (even ending with inline code or bold) must not be falsely flagged.
        let complete_inline_code = "# Summary\nRefactored routes in `src/router.rs`";
        let out_ok =
            finalize_compaction_summary(Some(complete_inline_code), Some("stop"), &history);
        assert!(!out_ok.contains("Deterministic State Snapshot"));
        assert_eq!(out_ok, complete_inline_code);

        let complete_bold = "# Summary\nAll checks **passing**";
        let out_bold = finalize_compaction_summary(Some(complete_bold), Some("end_turn"), &history);
        assert!(!out_bold.contains("Deterministic State Snapshot"));
        assert_eq!(out_bold, complete_bold);
    }

    #[test]
    fn mid_turn_compaction_preserves_recent_hot_tail_and_stable_prefix() {
        let tid = ThreadId::new();
        let turn_id = TurnId::new();
        let mut history = vec![dummy_user(tid, turn_id, "Implement caching layer")];
        for i in 0..10 {
            history.extend(dummy_tool_pair(
                tid,
                turn_id,
                &format!("pre-{i}"),
                "run_command",
                &format!(r#"{{"command":"step {i}"}}"#),
                &format!("output for step {i}"),
            ));
        }
        history.push(ThreadEvent::Compacted {
            thread_id: tid,
            turn_id,
            summary: "Compacted summary of steps 0..9.".into(),
            compacted_events: 21,
            estimated_tokens_before: 300_000,
            estimated_tokens_after: 500,
            timestamp: Utc::now(),
        });

        let msgs_step0 = events_to_messages(&history, turn_id, 200_000);
        // Should contain: System(Compacted), User(Continue...), plus last 3 tool batches (pre-7..pre-9)
        // with deterministically remapped tool_call_ids (so gateways never re-inject stripped thinking).
        assert_eq!(msgs_step0[0].role, ModelRole::System);
        assert_eq!(msgs_step0[1].role, ModelRole::User);
        let asst_call_ids: Vec<&str> = msgs_step0
            .iter()
            .filter(|m| m.role == ModelRole::Assistant)
            .flat_map(|m| m.tool_calls.iter().map(|tc| tc.id.as_str()))
            .collect();
        let tool_ids: Vec<&str> = msgs_step0
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        assert_eq!(asst_call_ids, tool_ids);
        assert_eq!(tool_ids, vec!["c21_0_pre-7", "c21_1_pre-8", "c21_2_pre-9"]);
        for id in &tool_ids {
            assert!(id.len() <= 40);
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            );
        }
        // Carried hot-tail assistant messages strip verbose reasoning & signature to save tokens.
        for m in &msgs_step0 {
            if m.role == ModelRole::Assistant {
                assert_eq!(m.reasoning_content.as_deref(), Some(""));
                assert_eq!(m.reasoning_signature, None);
            }
        }

        // Subsequent post-compaction step keeps the exact same prefix (KV-cache stability).
        history.extend(dummy_tool_pair(
            tid,
            turn_id,
            "post-0",
            "run_command",
            r#"{"command":"post step"}"#,
            "post output",
        ));
        let msgs_step1 = events_to_messages(&history, turn_id, 200_000);
        assert_eq!(&msgs_step1[..msgs_step0.len()], &msgs_step0[..]);
        assert_eq!(
            msgs_step1.last().and_then(|m| m.tool_call_id.as_deref()),
            Some("post-0")
        );
    }

    #[test]
    fn pre_turn_compaction_does_not_leak_previous_turn_tool_tail() {
        let tid = ThreadId::new();
        let turn1 = TurnId::new();
        let turn2 = TurnId::new();
        let mut history = vec![dummy_user(tid, turn1, "Turn 1")];
        history.extend(dummy_tool_pair(
            tid,
            turn1,
            "t1-call",
            "run_command",
            r#"{"command":"ls"}"#,
            "ok",
        ));
        history.push(ThreadEvent::AssistantMessage {
            thread_id: tid,
            turn_id: turn1,
            content: "Turn 1 done".into(),
            reasoning_summary: None,
            usage: None,
            timestamp: Utc::now(),
        });
        history.push(ThreadEvent::Compacted {
            thread_id: tid,
            turn_id: turn2,
            summary: "Turn 1 completed.".into(),
            compacted_events: 4,
            estimated_tokens_before: 100_000,
            estimated_tokens_after: 200,
            timestamp: Utc::now(),
        });
        history.push(dummy_user(tid, turn2, "Turn 2"));

        let msgs = events_to_messages(&history, turn2, 200_000);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, ModelRole::System);
        assert_eq!(msgs[1].role, ModelRole::User);
        assert_eq!(msgs[1].content, "Turn 2");
    }

    #[test]
    fn expand_swarm_command_injects_coordinator_reminder_without_matching_paths() {
        let with_task = expand_swarm_command("/swarm Implement auth and billing in parallel");
        assert!(with_task.starts_with("Implement auth and billing in parallel"));
        assert!(with_task.contains("<system-reminder>"));
        assert!(with_task.contains("`subagent`"));

        let trailing_task = expand_swarm_command("Implement auth and billing in parallel /swarm");
        assert!(trailing_task.starts_with("Implement auth and billing in parallel\n\n"));
        assert!(!trailing_task.contains("/swarm"));
        assert!(trailing_task.contains("<system-reminder>"));

        let bare = expand_swarm_command("  /SWARM  ");
        assert!(bare.contains("Swarm Coordinator mode"));
        assert!(bare.contains("<system-reminder>"));

        // Non-command path or normal prompt is untouched.
        assert_eq!(
            expand_swarm_command("/swarm/config.toml"),
            "/swarm/config.toml"
        );
        assert_eq!(
            expand_swarm_command("check /swarm/config.toml"),
            "check /swarm/config.toml"
        );
        assert_eq!(expand_swarm_command("hello world"), "hello world");

        // End-to-end event mapping expands `/swarm` for inference while stored event stays clean.
        let tid = ThreadId::new();
        let turn = TurnId::new();
        let history = vec![dummy_user(tid, turn, "/swarm Build parser and lexer")];
        let msgs = events_to_messages(&history, turn, 200_000);
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].content.starts_with("Build parser and lexer"));
        assert!(msgs[0].content.contains("<system-reminder>"));
    }

    #[test]
    fn mid_turn_hot_tail_folds_oversized_write_file_and_guards_low_yield_recompaction() {
        let tid = ThreadId::new();
        let turn_id = TurnId::new();
        let mut history = vec![dummy_user(tid, turn_id, "Write a large module")];

        let big_body = "pub fn line_item() -> usize { 42 }\n".repeat(600); // ~21KB
        let write_args = serde_json::json!({
            "path": "src/big_mod.rs",
            "content": big_body,
        })
        .to_string();
        history.extend(dummy_tool_pair(
            tid,
            turn_id,
            "big-write",
            "write_file",
            &write_args,
            "wrote 21000 bytes to src/big_mod.rs",
        ));
        history.push(ThreadEvent::Compacted {
            thread_id: tid,
            turn_id,
            summary: "Summary of work so far.\n".repeat(600),
            compacted_events: 3,
            estimated_tokens_before: 60_000,
            estimated_tokens_after: 4_000,
            timestamp: Utc::now(),
        });

        let msgs = events_to_messages(&history, turn_id, 100_000);
        let asst = msgs
            .iter()
            .find(|m| m.role == ModelRole::Assistant)
            .expect("carried hot-tail write_file assistant message");
        assert_eq!(asst.tool_calls.len(), 1);
        let parsed: Value = serde_json::from_str(&asst.tool_calls[0].arguments_json)
            .expect("folded write_file arguments must remain valid JSON");
        assert_eq!(parsed["path"], "src/big_mod.rs");
        assert!(
            parsed["content"]
                .as_str()
                .unwrap()
                .contains("omitted written file body already on disk")
        );
        assert!(
            estimate_message_tokens(asst) < 1_500,
            "folded hot-tail write_file must not bloat post-compaction baseline"
        );

        // Low-yield guard: adding 4 tiny tool pairs after a large summary (total >= 80% trigger,
        // but new content < threshold/3 and total < 90% hard ceiling) must NOT trigger
        // an immediate low-yield compaction.
        for i in 0..4 {
            history.extend(dummy_tool_pair(
                tid,
                turn_id,
                &format!("tiny-{i}"),
                "run_command",
                r#"{"command":"echo ok"}"#,
                "ok",
            ));
        }
        let active_tokens =
            estimate_messages_tokens(&build_active_messages(&history, turn_id, 10_000));
        // Choose budget so active_tokens is ~85% of step_budget (>= 80% trigger, < 90% hard cap).
        let step_budget = (active_tokens * 100) / 85;
        assert!(
            should_persist_mid_turn_compaction(
                &history,
                turn_id,
                step_budget,
                None,
                COMPACTION_TRIGGER_PCT,
            )
            .is_none(),
            "low-yield compaction right after prior checkpoint should be suppressed"
        );
        // Once approaching the 90% hard ceiling, compaction MUST still proceed.
        let tight_budget = (active_tokens * 100) / 93;
        assert!(
            should_persist_mid_turn_compaction(
                &history,
                turn_id,
                tight_budget,
                None,
                COMPACTION_TRIGGER_PCT,
            )
            .is_some(),
            "hard ceiling override must still allow compaction"
        );

        // Hot-tail budget scales proportionally with budget_tokens (10%, clamped [2_000, 32_000]).
        assert_eq!(hot_tail_token_budget(16_000), 2_000);
        assert_eq!(hot_tail_token_budget(100_000), 10_000);
        assert_eq!(hot_tail_token_budget(200_000), 20_000);
        assert_eq!(hot_tail_token_budget(900_000), 32_000);
        assert_eq!(hard_compaction_override_pct(80), 90);
        assert_eq!(hard_compaction_override_pct(90), 95);
    }
}

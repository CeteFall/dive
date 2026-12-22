//! Bidirectional translation between Dive domain types (`dive-proto`) and ACP v1 schema types.

use crate::schema as acp;
use base64::Engine;
use chrono::Utc;
use dive_proto::{
    FileAttachment, ImageAttachment, ThreadEvent, ThreadId, TokenUsage, ToolCall, ToolResult,
    TurnId, TurnStreamChunk,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;

/// Convert ACP `session/prompt` content blocks into Dive's `(prompt, images, files)`.
pub fn prompt_blocks_to_dive(
    blocks: &[acp::ContentBlock],
) -> (String, Vec<ImageAttachment>, Vec<FileAttachment>) {
    let mut text_parts: Vec<String> = Vec::new();
    let mut images: Vec<ImageAttachment> = Vec::new();
    let mut files: Vec<FileAttachment> = Vec::new();

    for block in blocks {
        match block {
            acp::ContentBlock::Text(t) => {
                if !t.text.is_empty() {
                    text_parts.push(t.text.clone());
                }
            }
            acp::ContentBlock::Image(img) => {
                let filename = img.uri.as_deref().and_then(filename_from_uri);
                images.push(ImageAttachment {
                    media_type: img.mime_type.clone(),
                    data_base64: img.data.clone(),
                    filename,
                });
            }
            acp::ContentBlock::ResourceLink(link) => {
                let mut line = format!("[Resource: {}]({})", link.name, link.uri);
                if let Some(desc) = link.description.as_deref()
                    && !desc.trim().is_empty()
                {
                    line.push_str(&format!(" — {desc}"));
                }
                text_parts.push(line);
            }
            acp::ContentBlock::Resource(embedded) => match &embedded.resource {
                acp::EmbeddedResourceResource::TextResourceContents(txt) => {
                    let filename = filename_from_uri(&txt.uri)
                        .unwrap_or_else(|| "resource.txt".to_string());
                    let media_type = txt
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "text/plain".to_string());
                    let bytes = txt.text.as_bytes();
                    files.push(FileAttachment {
                        filename,
                        media_type,
                        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                        size_bytes: bytes.len() as u64,
                        file_id: None,
                    });
                }
                acp::EmbeddedResourceResource::BlobResourceContents(blob) => {
                    let filename = filename_from_uri(&blob.uri)
                        .unwrap_or_else(|| "resource.bin".to_string());
                    let media_type = blob
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "application/octet-stream".to_string());
                    let size_bytes = base64::engine::general_purpose::STANDARD
                        .decode(blob.blob.trim())
                        .map(|b| b.len() as u64)
                        .unwrap_or(0);
                    files.push(FileAttachment {
                        filename,
                        media_type,
                        data_base64: blob.blob.clone(),
                        size_bytes,
                        file_id: None,
                    });
                }
                _ => {}
            },
            acp::ContentBlock::Audio(audio) => {
                text_parts.push(format!("[Audio attachment: {}]", audio.mime_type));
            }
            _ => {}
        }
    }

    (text_parts.join("\n\n"), images, files)
}

/// Convert Dive prompt text and attachments into ACP v1 `ContentBlock`s.
pub fn dive_prompt_to_acp_blocks(
    prompt: &str,
    images: &[ImageAttachment],
    files: &[FileAttachment],
    supports_images: bool,
    supports_embedded_context: bool,
) -> Vec<acp::ContentBlock> {
    let mut blocks = Vec::new();
    let mut effective_text = prompt.to_string();

    for file in files {
        let uri = format!("file:///{}", file.filename.trim_start_matches('/'));
        if supports_embedded_context {
            if file.is_text_like()
                && let Ok(bytes) = base64::engine::general_purpose::STANDARD
                    .decode(file.data_base64.trim())
                && let Ok(text) = String::from_utf8(bytes)
            {
                let res = acp::TextResourceContents::new(text, uri)
                    .mime_type(file.media_type.clone());
                blocks.push(acp::ContentBlock::Resource(acp::EmbeddedResource::new(
                    acp::EmbeddedResourceResource::TextResourceContents(res),
                )));
                continue;
            }
            let blob = acp::BlobResourceContents::new(file.data_base64.clone(), uri)
                .mime_type(file.media_type.clone());
            blocks.push(acp::ContentBlock::Resource(acp::EmbeddedResource::new(
                acp::EmbeddedResourceResource::BlobResourceContents(blob),
            )));
        } else if file.is_text_like()
            && let Ok(bytes) = base64::engine::general_purpose::STANDARD
                .decode(file.data_base64.trim())
            && let Ok(text) = String::from_utf8(bytes)
        {
            if !effective_text.is_empty() {
                effective_text.push_str("\n\n");
            }
            effective_text.push_str(&format!("--- File: {} ---\n{}\n", file.filename, text));
        } else {
            if !effective_text.is_empty() {
                effective_text.push_str("\n\n");
            }
            effective_text.push_str(&format!(
                "[Attached file: {} ({}, {} bytes)]",
                file.filename, file.media_type, file.size_bytes
            ));
        }
    }

    if !effective_text.is_empty() || (images.is_empty() && blocks.is_empty()) {
        blocks.insert(
            0,
            acp::ContentBlock::Text(acp::TextContent::new(effective_text)),
        );
    }

    for img in images {
        if supports_images {
            let mut content =
                acp::ImageContent::new(img.data_base64.clone(), img.media_type.clone());
            if let Some(name) = img.filename.as_deref() {
                content = content.uri(format!("file:///{}", name.trim_start_matches('/')));
            }
            blocks.push(acp::ContentBlock::Image(content));
        } else {
            blocks.push(acp::ContentBlock::Text(acp::TextContent::new(format!(
                "[Attached image: {} ({})]",
                img.filename.as_deref().unwrap_or("image"),
                img.media_type
            ))));
        }
    }

    blocks
}

fn filename_from_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_part = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    PathBuf::from(path_part)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

/// Map a Dive built-in tool name to the closest ACP [`acp::ToolKind`].
pub fn dive_tool_kind(name: &str) -> acp::ToolKind {
    match name {
        "read_file" | "list_dir" => acp::ToolKind::Read,
        "find_files" | "search_text" => acp::ToolKind::Search,
        "edit_file" | "multi_edit" | "write_file" => acp::ToolKind::Edit,
        "run_command" | "job_output" | "job_list" | "job_kill" => acp::ToolKind::Execute,
        "web_search" | "web_fetch" => acp::ToolKind::Fetch,
        "todo_write" => acp::ToolKind::Think,
        _ => acp::ToolKind::Other,
    }
}

fn extract_tool_locations(args: &Value) -> Vec<acp::ToolCallLocation> {
    let mut locs = Vec::new();
    if let Some(path) = args.get("path").and_then(Value::as_str)
        && !path.trim().is_empty()
    {
        let mut loc = acp::ToolCallLocation::new(PathBuf::from(path));
        if let Some(line) = args
            .get("start_line")
            .or_else(|| args.get("line"))
            .and_then(Value::as_u64)
        {
            loc = loc.line(line as u32);
        }
        locs.push(loc);
    }
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        for edit in edits {
            if let Some(path) = edit.get("path").and_then(Value::as_str)
                && !path.trim().is_empty()
            {
                locs.push(acp::ToolCallLocation::new(PathBuf::from(path)));
            }
        }
    }
    locs
}

fn tool_call_title(name: &str, args: &Value) -> String {
    if let Some(path) = args.get("path").and_then(Value::as_str) {
        return format!("{name} {path}");
    }
    if let Some(cmd) = args.get("command").and_then(Value::as_str) {
        let preview: String = cmd.chars().take(72).collect();
        return format!("$ {preview}");
    }
    if let Some(q) = args
        .get("query")
        .or_else(|| args.get("pattern"))
        .and_then(Value::as_str)
    {
        let preview: String = q.chars().take(64).collect();
        return format!("{name} {preview}");
    }
    if let Some(url) = args.get("url").and_then(Value::as_str) {
        return format!("{name} {url}");
    }
    name.to_string()
}

fn todo_write_args_to_plan(args: &Value) -> Option<acp::Plan> {
    let todos = args.get("todos").and_then(Value::as_array)?;
    let mut entries = Vec::with_capacity(todos.len());
    for item in todos {
        let content = item
            .get("content")
            .or_else(|| item.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if content.is_empty() {
            continue;
        }
        let status = match item.get("status").and_then(Value::as_str) {
            Some("in_progress") => acp::PlanEntryStatus::InProgress,
            Some("completed" | "done") => acp::PlanEntryStatus::Completed,
            _ => acp::PlanEntryStatus::Pending,
        };
        let priority = match item.get("priority").and_then(Value::as_str) {
            Some("high") => acp::PlanEntryPriority::High,
            Some("low") => acp::PlanEntryPriority::Low,
            _ => acp::PlanEntryPriority::Medium,
        };
        entries.push(acp::PlanEntry::new(content, priority, status));
    }
    if entries.is_empty() {
        None
    } else {
        Some(acp::Plan::new(entries))
    }
}

/// Translate a single Dive [`TurnStreamChunk`] into zero or more ACP v1 [`acp::SessionUpdate`]s.
pub fn turn_chunk_to_acp_updates(chunk: &TurnStreamChunk) -> Vec<acp::SessionUpdate> {
    match chunk {
        TurnStreamChunk::ReasoningDelta(text) if !text.is_empty() => {
            vec![acp::SessionUpdate::AgentThoughtChunk(
                acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                    text.clone(),
                ))),
            )]
        }
        TurnStreamChunk::ContentDelta(text) if !text.is_empty() => {
            vec![acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                    text.clone(),
                ))),
            )]
        }
        TurnStreamChunk::ToolInvoked(call) => {
            let parsed_args: Value =
                serde_json::from_str(&call.arguments_json).unwrap_or_else(|_| json!({}));
            let mut updates = Vec::new();
            let tc = acp::ToolCall::new(call.id.clone(), tool_call_title(&call.name, &parsed_args))
                .name(call.name.clone())
                .kind(dive_tool_kind(&call.name))
                .status(acp::ToolCallStatus::InProgress)
                .locations(extract_tool_locations(&parsed_args))
                .raw_input(parsed_args.clone());
            updates.push(acp::SessionUpdate::ToolCall(tc));
            if call.name == "todo_write"
                && let Some(plan) = todo_write_args_to_plan(&parsed_args)
            {
                updates.push(acp::SessionUpdate::Plan(plan));
            }
            updates
        }
        TurnStreamChunk::ToolCompleted(res) => {
            let status = if res.is_error {
                acp::ToolCallStatus::Failed
            } else {
                acp::ToolCallStatus::Completed
            };
            let fields = acp::ToolCallUpdateFields::new()
                .status(status)
                .name(res.name.clone())
                .content(vec![acp::ToolCallContent::from(acp::ContentBlock::Text(
                    acp::TextContent::new(res.output.clone()),
                ))])
                .raw_output(json!({
                    "output": res.output,
                    "is_error": res.is_error,
                    "duration_ms": res.duration_ms,
                }));
            vec![acp::SessionUpdate::ToolCallUpdate(
                acp::ToolCallUpdate::new(res.tool_call_id.clone(), fields),
            )]
        }
        TurnStreamChunk::TitleUpdated(summary) => {
            vec![acp::SessionUpdate::SessionInfoUpdate(
                acp::SessionInfoUpdate::new()
                    .title(summary.title.clone())
                    .updated_at(summary.updated_at.to_rfc3339()),
            )]
        }
        TurnStreamChunk::StepStarted { .. }
        | TurnStreamChunk::Usage(_)
        | TurnStreamChunk::SubagentUpdated(_)
        | TurnStreamChunk::ContextHandoff(_)
        | TurnStreamChunk::TitleGenerating
        | TurnStreamChunk::ReasoningDelta(_)
        | TurnStreamChunk::ContentDelta(_) => Vec::new(),
    }
}

/// Extract model IDs advertised in an ACP agent's `SessionConfigOption` list.
pub fn extract_models_from_config_options(options: &[acp::SessionConfigOption]) -> Vec<String> {
    let mut models = Vec::new();
    for opt in options {
        let is_model_opt = matches!(opt.category, Some(acp::SessionConfigOptionCategory::Model))
            || opt.id.0.eq_ignore_ascii_case("model");
        if !is_model_opt {
            continue;
        }
        if let acp::SessionConfigKind::Select(sel) = &opt.kind {
            if !sel.current_value.0.is_empty()
                && !models.iter().any(|m: &String| m == sel.current_value.0.as_ref())
            {
                models.push(sel.current_value.0.to_string());
            }
            match &sel.options {
                acp::SessionConfigSelectOptions::Ungrouped(items) => {
                    for item in items {
                        let id = item.value.0.to_string();
                        if !id.is_empty() && !models.contains(&id) {
                            models.push(id);
                        }
                    }
                }
                acp::SessionConfigSelectOptions::Grouped(groups) => {
                    for g in groups {
                        for item in &g.options {
                            let id = item.value.0.to_string();
                            if !id.is_empty() && !models.contains(&id) {
                                models.push(id);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    models
}

#[derive(Debug, Clone)]
struct TrackedAcpTool {
    name: String,
    title: String,
    started_at: std::time::Instant,
    completed: bool,
    accumulated_output: String,
}

/// Stateful translator that converts a stream of ACP [`acp::SessionUpdate`]s from an external
/// ACP harness into Dive [`TurnStreamChunk`]s and persisted [`ThreadEvent`]s.
pub struct AcpTurnTranslator {
    thread_id: ThreadId,
    turn_id: TurnId,
    answer: String,
    reasoning: String,
    tools: HashMap<String, TrackedAcpTool>,
    plan_seq: u64,
    last_usage: Option<TokenUsage>,
}

impl AcpTurnTranslator {
    pub fn new(thread_id: ThreadId, turn_id: TurnId) -> Self {
        Self {
            thread_id,
            turn_id,
            answer: String::new(),
            reasoning: String::new(),
            tools: HashMap::new(),
            plan_seq: 0,
            last_usage: None,
        }
    }

    pub fn answer(&self) -> &str {
        &self.answer
    }

    pub fn reasoning(&self) -> Option<String> {
        let trimmed = self.reasoning.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    pub fn usage(&self) -> Option<TokenUsage> {
        self.last_usage
    }

    /// Process one incoming [`acp::SessionUpdate`], returning live [`TurnStreamChunk`]s and
    /// any durable [`ThreadEvent`]s to persist in the store.
    pub fn on_update(
        &mut self,
        update: &acp::SessionUpdate,
    ) -> (Vec<TurnStreamChunk>, Vec<ThreadEvent>) {
        let mut chunks = Vec::new();
        let mut events = Vec::new();

        match update {
            acp::SessionUpdate::AgentMessageChunk(chunk) => {
                let text = content_block_to_text(&chunk.content);
                if !text.is_empty() {
                    self.answer.push_str(&text);
                    chunks.push(TurnStreamChunk::ContentDelta(text));
                }
            }
            acp::SessionUpdate::AgentThoughtChunk(chunk) => {
                let text = content_block_to_text(&chunk.content);
                if !text.is_empty() {
                    self.reasoning.push_str(&text);
                    chunks.push(TurnStreamChunk::ReasoningDelta(text));
                }
            }
            acp::SessionUpdate::ToolCall(tc) => {
                let id = tc.tool_call_id.0.to_string();
                let name = tc
                    .name
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| map_acp_kind_to_name(tc.kind, &tc.title));
                let args_json = tc
                    .raw_input
                    .as_ref()
                    .and_then(|v| serde_json::to_string(v).ok())
                    .unwrap_or_else(|| json!({ "title": tc.title }).to_string());

                let call = ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments_json: args_json.clone(),
                };
                self.tools.insert(
                    id.clone(),
                    TrackedAcpTool {
                        name: name.clone(),
                        title: tc.title.clone(),
                        started_at: std::time::Instant::now(),
                        completed: false,
                        accumulated_output: format_tool_call_output(
                            &tc.content,
                            tc.raw_output.as_ref(),
                        ),
                    },
                );
                chunks.push(TurnStreamChunk::ToolInvoked(call.clone()));
                events.push(ThreadEvent::ToolInvoked {
                    thread_id: self.thread_id,
                    turn_id: self.turn_id,
                    call,
                    brief: Some(tc.title.clone()),
                    reasoning_content: None,
                    reasoning_signature: None,
                    usage: None,
                    timestamp: Utc::now(),
                });

                // Some ACP agents emit an already-completed ToolCall in one shot.
                if matches!(
                    tc.status,
                    acp::ToolCallStatus::Completed | acp::ToolCallStatus::Failed
                ) {
                    let output = format_tool_call_output(&tc.content, tc.raw_output.as_ref());
                    let is_error = matches!(tc.status, acp::ToolCallStatus::Failed);
                    if let Some(tracked) = self.tools.get_mut(&id) {
                        tracked.completed = true;
                    }
                    let result = ToolResult {
                        tool_call_id: id,
                        name,
                        output,
                        is_error,
                        duration_ms: Some(0),
                    };
                    chunks.push(TurnStreamChunk::ToolCompleted(result.clone()));
                    events.push(ThreadEvent::ToolCompleted {
                        thread_id: self.thread_id,
                        turn_id: self.turn_id,
                        result,
                        timestamp: Utc::now(),
                    });
                }
            }
            acp::SessionUpdate::ToolCallUpdate(upd) => {
                let id = upd.tool_call_id.0.to_string();
                let is_terminal = matches!(
                    upd.fields.status,
                    Some(acp::ToolCallStatus::Completed | acp::ToolCallStatus::Failed)
                );

                // If we never saw an initial ToolCall, synthesize one now.
                if !self.tools.contains_key(&id) {
                    let title = upd
                        .fields
                        .title
                        .clone()
                        .unwrap_or_else(|| "tool".to_string());
                    let name = upd
                        .fields
                        .name
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| {
                            map_acp_kind_to_name(upd.fields.kind.unwrap_or_default(), &title)
                        });
                    let args_json = upd
                        .fields
                        .raw_input
                        .as_ref()
                        .and_then(|v| serde_json::to_string(v).ok())
                        .unwrap_or_else(|| json!({ "title": title }).to_string());
                    let call = ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments_json: args_json.clone(),
                    };
                    self.tools.insert(
                        id.clone(),
                        TrackedAcpTool {
                            name: name.clone(),
                            title: title.clone(),
                            started_at: std::time::Instant::now(),
                            completed: false,
                            accumulated_output: String::new(),
                        },
                    );
                    chunks.push(TurnStreamChunk::ToolInvoked(call.clone()));
                    events.push(ThreadEvent::ToolInvoked {
                        thread_id: self.thread_id,
                        turn_id: self.turn_id,
                        call,
                        brief: Some(title),
                        reasoning_content: None,
                        reasoning_signature: None,
                        usage: None,
                        timestamp: Utc::now(),
                    });
                } else if let Some(tracked) = self.tools.get_mut(&id) {
                    if let Some(n) = upd.fields.name.as_deref()
                        && !n.trim().is_empty()
                    {
                        tracked.name = n.to_string();
                    }
                    if let Some(t) = upd.fields.title.as_deref()
                        && !t.trim().is_empty()
                    {
                        tracked.title = t.to_string();
                    }
                }

                if let Some(tracked) = self.tools.get_mut(&id) {
                    let delta_out = format_tool_call_output(
                        upd.fields.content.as_deref().unwrap_or(&[]),
                        upd.fields.raw_output.as_ref(),
                    );
                    if !delta_out.is_empty() {
                        if !tracked.accumulated_output.is_empty()
                            && !tracked.accumulated_output.ends_with('\n')
                        {
                            tracked.accumulated_output.push('\n');
                        }
                        tracked.accumulated_output.push_str(&delta_out);
                    }
                }

                if is_terminal {
                    let (name, duration_ms, already_completed, fallback_output) =
                        if let Some(tracked) = self.tools.get_mut(&id) {
                            let done = tracked.completed;
                            tracked.completed = true;
                            (
                                tracked.name.clone(),
                                tracked.started_at.elapsed().as_millis() as u64,
                                done,
                                std::mem::take(&mut tracked.accumulated_output),
                            )
                        } else {
                            ("tool".to_string(), 0, false, String::new())
                        };
                    if !already_completed {
                        let direct_output = format_tool_call_output(
                            upd.fields.content.as_deref().unwrap_or(&[]),
                            upd.fields.raw_output.as_ref(),
                        );
                        let output = if !direct_output.is_empty() {
                            direct_output
                        } else {
                            fallback_output
                        };
                        let is_error =
                            matches!(upd.fields.status, Some(acp::ToolCallStatus::Failed));
                        let result = ToolResult {
                            tool_call_id: id,
                            name,
                            output,
                            is_error,
                            duration_ms: Some(duration_ms),
                        };
                        chunks.push(TurnStreamChunk::ToolCompleted(result.clone()));
                        events.push(ThreadEvent::ToolCompleted {
                            thread_id: self.thread_id,
                            turn_id: self.turn_id,
                            result,
                            timestamp: Utc::now(),
                        });
                    }
                }
            }
            acp::SessionUpdate::Plan(plan) => {
                self.emit_plan_as_todo(&plan.entries, &mut chunks, &mut events);
            }
            acp::SessionUpdate::PlanUpdate(plan_upd) => {
                if let acp::PlanUpdateContent::Items(items) = &plan_upd.plan {
                    self.emit_plan_as_todo(&items.entries, &mut chunks, &mut events);
                }
            }
            acp::SessionUpdate::UsageUpdate(usage) => {
                let tu = TokenUsage {
                    prompt_tokens: usage.used,
                    completion_tokens: 0,
                    cache_hit_tokens: 0,
                    duration_ms: 0,
                };
                self.last_usage = Some(tu);
                chunks.push(TurnStreamChunk::Usage(tu));
            }
            _ => {}
        }

        (chunks, events)
    }

    /// Close out any still-open tool calls at turn end (e.g. on cancellation or agent omission).
    pub fn finalize_open_tools(&mut self, cancelled: bool) -> (Vec<TurnStreamChunk>, Vec<ThreadEvent>) {
        let mut chunks = Vec::new();
        let mut events = Vec::new();
        for (id, tracked) in &mut self.tools {
            if tracked.completed {
                continue;
            }
            tracked.completed = true;
            let result = ToolResult {
                tool_call_id: id.clone(),
                name: tracked.name.clone(),
                output: if cancelled {
                    "cancelled".to_string()
                } else {
                    format!("completed ({})", tracked.title)
                },
                is_error: cancelled,
                duration_ms: Some(tracked.started_at.elapsed().as_millis() as u64),
            };
            chunks.push(TurnStreamChunk::ToolCompleted(result.clone()));
            events.push(ThreadEvent::ToolCompleted {
                thread_id: self.thread_id,
                turn_id: self.turn_id,
                result,
                timestamp: Utc::now(),
            });
        }
        (chunks, events)
    }

    fn emit_plan_as_todo(
        &mut self,
        entries: &[acp::PlanEntry],
        chunks: &mut Vec<TurnStreamChunk>,
        events: &mut Vec<ThreadEvent>,
    ) {
        if entries.is_empty() {
            return;
        }
        self.plan_seq += 1;
        let call_id = format!("acp-plan-{}", self.plan_seq);
        let todos: Vec<Value> = entries
            .iter()
            .enumerate()
            .map(|(idx, e)| {
                let status = match e.status {
                    acp::PlanEntryStatus::Pending => "pending",
                    acp::PlanEntryStatus::InProgress => "in_progress",
                    acp::PlanEntryStatus::Completed => "completed",
                    _ => "pending",
                };
                json!({
                    "id": (idx + 1).to_string(),
                    "content": e.content,
                    "status": status,
                })
            })
            .collect();
        let args_json = json!({ "todos": todos }).to_string();
        let call = ToolCall {
            id: call_id.clone(),
            name: "todo_write".to_string(),
            arguments_json: args_json,
        };
        let result = ToolResult {
            tool_call_id: call_id,
            name: "todo_write".to_string(),
            output: format!("Updated {} plan items", entries.len()),
            is_error: false,
            duration_ms: Some(0),
        };
        chunks.push(TurnStreamChunk::ToolInvoked(call.clone()));
        chunks.push(TurnStreamChunk::ToolCompleted(result.clone()));
        events.push(ThreadEvent::ToolInvoked {
            thread_id: self.thread_id,
            turn_id: self.turn_id,
            call,
            brief: Some("Plan updated".to_string()),
            reasoning_content: None,
            reasoning_signature: None,
            usage: None,
            timestamp: Utc::now(),
        });
        events.push(ThreadEvent::ToolCompleted {
            thread_id: self.thread_id,
            turn_id: self.turn_id,
            result,
            timestamp: Utc::now(),
        });
    }
}

fn content_block_to_text(block: &acp::ContentBlock) -> String {
    match block {
        acp::ContentBlock::Text(t) => t.text.clone(),
        acp::ContentBlock::ResourceLink(l) => format!("[{}]({})", l.name, l.uri),
        acp::ContentBlock::Resource(r) => match &r.resource {
            acp::EmbeddedResourceResource::TextResourceContents(t) => t.text.clone(),
            acp::EmbeddedResourceResource::BlobResourceContents(b) => {
                format!("[binary resource: {}]", b.uri)
            }
            _ => String::new(),
        },
        acp::ContentBlock::Image(img) => format!("[image: {}]", img.mime_type),
        acp::ContentBlock::Audio(aud) => format!("[audio: {}]", aud.mime_type),
        _ => String::new(),
    }
}

fn map_acp_kind_to_name(kind: acp::ToolKind, title: &str) -> String {
    match kind {
        acp::ToolKind::Read => "read_file".to_string(),
        acp::ToolKind::Edit => "edit_file".to_string(),
        acp::ToolKind::Delete => "delete_file".to_string(),
        acp::ToolKind::Move => "move_file".to_string(),
        acp::ToolKind::Search => "search_text".to_string(),
        acp::ToolKind::Execute => "run_command".to_string(),
        acp::ToolKind::Think => "think".to_string(),
        acp::ToolKind::Fetch => "web_fetch".to_string(),
        acp::ToolKind::SwitchMode => "switch_mode".to_string(),
        _ => title
            .split_whitespace()
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("tool")
            .to_string(),
    }
}

fn format_tool_call_output(content: &[acp::ToolCallContent], raw_output: Option<&Value>) -> String {
    let mut parts = Vec::new();
    for item in content {
        match item {
            acp::ToolCallContent::Content(c) => {
                let text = content_block_to_text(&c.content);
                if !text.is_empty() {
                    parts.push(text);
                }
            }
            acp::ToolCallContent::Diff(diff) => {
                let header = format!("--- {}\n+++ {}", diff.path.display(), diff.path.display());
                let old_lines = diff.old_text.as_deref().unwrap_or("");
                parts.push(format!(
                    "{header}\n- old ({} chars)\n+ new ({} chars)\n{}",
                    old_lines.len(),
                    diff.new_text.len(),
                    diff.new_text
                ));
            }
            acp::ToolCallContent::Terminal(term) => {
                parts.push(format!("[terminal: {}]", term.terminal_id));
            }
            acp::ToolCallContent::Session(s) => {
                parts.push(format!("[session: {}]", s.session_id));
            }
            _ => {}
        }
    }
    if !parts.is_empty() {
        return parts.join("\n");
    }
    if let Some(raw) = raw_output {
        if let Some(s) = raw.as_str() {
            return s.to_string();
        }
        for key in ["formatted_output", "aggregated_output", "output", "text"] {
            if let Some(s) = raw.get(key).and_then(Value::as_str)
                && !s.is_empty()
            {
                return s.to_string();
            }
        }
        let stdout = raw.get("stdout").and_then(Value::as_str).unwrap_or("");
        let stderr = raw.get("stderr").and_then(Value::as_str).unwrap_or("");
        if !stdout.is_empty() || !stderr.is_empty() {
            return match (stdout.is_empty(), stderr.is_empty()) {
                (false, true) => stdout.to_string(),
                (true, false) => stderr.to_string(),
                (false, false) => format!("{stdout}\n{stderr}"),
                (true, true) => String::new(),
            };
        }
        if let Ok(pretty) = serde_json::to_string_pretty(raw) {
            return pretty;
        }
    }
    String::new()
}

use crate::repair::repair_tool_arguments_json;
use crate::{LlmError, StreamDelta};
use dive_proto::{InferenceResponse, TokenUsage, ToolCall};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

pub(crate) fn extract_openai_cache_hit_tokens(val: &Value) -> Option<u64> {
    // Check all standard OpenAI / DeepSeek / Anthropic-style usage fields and take the maximum so
    // an endpoint that emits `0` in one field while populating another (e.g. `prompt_cache_hit_tokens: 0`
    // alongside `prompt_tokens_details.cached_tokens: 12000`) never masks the real cache hit count.
    [
        val["prompt_cache_hit_tokens"].as_u64(),
        val["prompt_tokens_details"]["cached_tokens"].as_u64(),
        val["input_tokens_details"]["cached_tokens"].as_u64(),
        val["cache_read_input_tokens"].as_u64(),
    ]
    .into_iter()
    .flatten()
    .max()
}

pub(crate) fn parse_openai_usage(val: &Value) -> Option<TokenUsage> {
    let prompt_tokens = val["prompt_tokens"]
        .as_u64()
        .or_else(|| val["input_tokens"].as_u64())
        .unwrap_or(0);
    let raw_completion = val["completion_tokens"]
        .as_u64()
        .or_else(|| val["output_tokens"].as_u64())
        .unwrap_or(0);
    let reasoning_tokens = val["completion_tokens_details"]["reasoning_tokens"]
        .as_u64()
        .or_else(|| val["output_tokens_details"]["reasoning_tokens"].as_u64())
        .unwrap_or(0);
    // Some OpenAI-compatible streaming gateways report `completion_tokens` excluding reasoning
    // tokens (e.g. completion_tokens=1, reasoning_tokens=9); take max to avoid under-reporting
    // while never double-counting gateways that already include reasoning in completion_tokens.
    let completion_tokens = raw_completion.max(reasoning_tokens);
    let cache_hit_tokens = extract_openai_cache_hit_tokens(val).unwrap_or(0);
    (prompt_tokens > 0 || completion_tokens > 0 || cache_hit_tokens > 0).then_some(TokenUsage {
        prompt_tokens,
        completion_tokens,
        cache_hit_tokens,
        duration_ms: 0,
    })
}

pub(crate) fn parse_anthropic_usage(val: &Value) -> Option<TokenUsage> {
    let input = val["input_tokens"].as_u64().unwrap_or(0);
    let cache_create = val["cache_creation_input_tokens"].as_u64().unwrap_or(0);
    let cache_read = val["cache_read_input_tokens"].as_u64().unwrap_or(0);
    let prompt_tokens = input + cache_create + cache_read;
    let completion_tokens = val["output_tokens"].as_u64().unwrap_or(0);
    (prompt_tokens > 0 || completion_tokens > 0 || cache_read > 0).then_some(TokenUsage {
        prompt_tokens,
        completion_tokens,
        cache_hit_tokens: cache_read,
        duration_ms: 0,
    })
}

#[allow(clippy::too_many_arguments)]
fn assemble_response(
    model: String,
    content: String,
    reasoning: String,
    reasoning_signature: Option<String>,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    fallback_id_prefix: &str,
    prompt_cache_hit_tokens: Option<u32>,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
) -> InferenceResponse {
    let tool_calls = tool_calls
        .into_values()
        .filter(|tc| !tc.name.is_empty())
        .map(|tc| ToolCall {
            id: if tc.id.is_empty() {
                format!("{fallback_id_prefix}_{}", tc.name)
            } else {
                tc.id
            },
            name: tc.name,
            arguments_json: repair_tool_arguments_json(&tc.arguments),
        })
        .collect();

    InferenceResponse {
        model,
        content,
        reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
        reasoning_signature: reasoning_signature.filter(|s| !s.is_empty()),
        tool_calls,
        prompt_cache_hit_tokens,
        usage,
        finish_reason,
    }
}

fn build_ready_tool_call(tc: &PartialToolCall, fallback_id_prefix: &str) -> Option<ToolCall> {
    if tc.name.is_empty() {
        return None;
    }
    Some(ToolCall {
        id: if tc.id.is_empty() {
            format!("{fallback_id_prefix}_{}", tc.name)
        } else {
            tc.id.clone()
        },
        name: tc.name.clone(),
        arguments_json: repair_tool_arguments_json(&tc.arguments),
    })
}

/// Pure, IO-free SSE line accumulator for DeepSeek / OpenAI-compatible streams.
#[derive(Debug)]
pub struct SseAccumulator {
    model: String,
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    emitted_ready: HashSet<usize>,
    prompt_cache_hit_tokens: Option<u32>,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
}

impl SseAccumulator {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            content: String::new(),
            reasoning: String::new(),
            tool_calls: BTreeMap::new(),
            emitted_ready: HashSet::new(),
            prompt_cache_hit_tokens: None,
            usage: None,
            finish_reason: None,
        }
    }

    pub fn feed_sse_line(&mut self, line: &str) -> Result<Vec<StreamDelta>, LlmError> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(Vec::new());
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }

        let chunk: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Malformed(e.to_string()))?;

        if let Some(m) = chunk["model"].as_str() {
            self.model = m.to_string();
        }

        let mut deltas = Vec::new();
        let cache_hit = extract_openai_cache_hit_tokens(&chunk["usage"]);
        if let Some(hit) = cache_hit {
            let hit_u32 = hit as u32;
            let merged = self
                .prompt_cache_hit_tokens
                .map_or(hit_u32, |prev| prev.max(hit_u32));
            self.prompt_cache_hit_tokens = Some(merged);
            deltas.push(StreamDelta::CacheHitTokens(merged));
        }
        if let Some(mut u) = parse_openai_usage(&chunk["usage"]) {
            if let Some(prev) = self.usage {
                u.prompt_tokens = u.prompt_tokens.max(prev.prompt_tokens);
                u.completion_tokens = u.completion_tokens.max(prev.completion_tokens);
                u.cache_hit_tokens = u.cache_hit_tokens.max(prev.cache_hit_tokens);
            }
            if let Some(hit) = self.prompt_cache_hit_tokens {
                u.cache_hit_tokens = u.cache_hit_tokens.max(u64::from(hit));
            }
            self.usage = Some(u);
            deltas.push(StreamDelta::Usage(u));
        }

        if let Some(choice) = chunk["choices"].get(0) {
            if let Some(reason) = choice["finish_reason"].as_str().filter(|s| !s.is_empty()) {
                self.finish_reason = Some(reason.to_string());
            }
            if let Some(delta) = choice.get("delta") {
                let reasoning_piece = delta["reasoning_content"]
                    .as_str()
                    .or_else(|| delta["reasoning"].as_str());
                if let Some(r) = reasoning_piece
                    && !r.is_empty()
                {
                    self.reasoning.push_str(r);
                    deltas.push(StreamDelta::Reasoning(r.to_string()));
                }
                if let Some(c) = delta["content"].as_str()
                    && !c.is_empty()
                {
                    self.content.push_str(c);
                    deltas.push(StreamDelta::Content(c.to_string()));
                }
                if let Some(tcs) = delta["tool_calls"].as_array() {
                    for tc in tcs {
                        let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                        let ready_indices: Vec<usize> = self
                            .tool_calls
                            .keys()
                            .copied()
                            .filter(|&prev| prev < idx && !self.emitted_ready.contains(&prev))
                            .collect();
                        for prev_idx in ready_indices {
                            if let Some(prev) = self.tool_calls.get(&prev_idx)
                                && let Some(call) = build_ready_tool_call(prev, "call")
                            {
                                self.emitted_ready.insert(prev_idx);
                                deltas.push(StreamDelta::ToolCallReady(call));
                            }
                        }
                        let entry = self.tool_calls.entry(idx).or_default();
                        if let Some(id) = tc["id"].as_str() {
                            entry.id.push_str(id);
                        }
                        if let Some(name) = tc["function"]["name"].as_str() {
                            entry.name.push_str(name);
                        }
                        if let Some(args) = tc["function"]["arguments"].as_str() {
                            entry.arguments.push_str(args);
                        }
                    }
                }
            }
        }

        Ok(deltas)
    }

    pub fn finish(self) -> InferenceResponse {
        assemble_response(
            self.model,
            self.content,
            self.reasoning,
            None,
            self.tool_calls,
            "call",
            self.prompt_cache_hit_tokens,
            self.usage,
            self.finish_reason,
        )
    }
}

/// Pure, IO-free SSE accumulator for Anthropic Messages API streams.
#[derive(Debug)]
pub struct AnthropicSseAccumulator {
    model: String,
    content: String,
    reasoning: String,
    reasoning_signature: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    emitted_ready: HashSet<usize>,
    prompt_cache_hit_tokens: Option<u32>,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
}

impl AnthropicSseAccumulator {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            content: String::new(),
            reasoning: String::new(),
            reasoning_signature: String::new(),
            tool_calls: BTreeMap::new(),
            emitted_ready: HashSet::new(),
            prompt_cache_hit_tokens: None,
            usage: None,
            finish_reason: None,
        }
    }

    pub fn feed_sse_line(&mut self, line: &str) -> Result<Vec<StreamDelta>, LlmError> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(Vec::new());
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }

        let event: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Malformed(e.to_string()))?;

        let mut deltas = Vec::new();
        match event["type"].as_str() {
            Some("message_start") => {
                if let Some(m) = event["message"]["model"].as_str() {
                    self.model = m.to_string();
                }
                if let Some(hit) = event["message"]["usage"]["cache_read_input_tokens"].as_u64() {
                    let hit_u32 = hit as u32;
                    self.prompt_cache_hit_tokens = Some(hit_u32);
                    deltas.push(StreamDelta::CacheHitTokens(hit_u32));
                }
                if let Some(u) = parse_anthropic_usage(&event["message"]["usage"]) {
                    self.usage = Some(u);
                    deltas.push(StreamDelta::Usage(u));
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    self.finish_reason = Some(reason.to_string());
                }
                let usage_val = &event["usage"];
                if usage_val.is_object() {
                    if let Some(hit) = usage_val["cache_read_input_tokens"].as_u64() {
                        let hit_u32 = hit as u32;
                        if hit_u32 > 0 || self.prompt_cache_hit_tokens.is_none() {
                            self.prompt_cache_hit_tokens = Some(hit_u32);
                            deltas.push(StreamDelta::CacheHitTokens(hit_u32));
                        }
                    }
                    let mut u = self.usage.unwrap_or_default();
                    let mut changed = false;
                    if let Some(parsed) = parse_anthropic_usage(usage_val) {
                        if parsed.prompt_tokens > u.prompt_tokens {
                            u.prompt_tokens = parsed.prompt_tokens;
                            changed = true;
                        }
                        if parsed.cache_hit_tokens > u.cache_hit_tokens {
                            u.cache_hit_tokens = parsed.cache_hit_tokens;
                            changed = true;
                        }
                        if parsed.completion_tokens > u.completion_tokens {
                            u.completion_tokens = parsed.completion_tokens;
                            changed = true;
                        }
                    } else if let Some(out) = usage_val["output_tokens"].as_u64() {
                        u.completion_tokens = u.completion_tokens.max(out);
                        changed = true;
                    }
                    if changed {
                        self.usage = Some(u);
                        deltas.push(StreamDelta::Usage(u));
                    }
                }
            }
            Some("content_block_start") => {
                let idx = event["index"].as_u64().unwrap_or(0) as usize;
                let block = &event["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        let entry = self.tool_calls.entry(idx).or_default();
                        if let Some(id) = block["id"].as_str() {
                            entry.id = id.to_string();
                        }
                        if let Some(name) = block["name"].as_str() {
                            entry.name = name.to_string();
                        }
                        if let Some(obj) = block["input"].as_object()
                            && !obj.is_empty()
                            && let Ok(s) = serde_json::to_string(obj)
                        {
                            entry.arguments = s;
                        }
                    }
                    Some("text") => {
                        if let Some(t) = block["text"].as_str()
                            && !t.is_empty()
                        {
                            self.content.push_str(t);
                            deltas.push(StreamDelta::Content(t.to_string()));
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = block["thinking"].as_str()
                            && !t.is_empty()
                        {
                            self.reasoning.push_str(t);
                            deltas.push(StreamDelta::Reasoning(t.to_string()));
                        }
                        if let Some(sig) = block["signature"].as_str()
                            && !sig.is_empty()
                        {
                            self.reasoning_signature.push_str(sig);
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                let idx = event["index"].as_u64().unwrap_or(0) as usize;
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(t) = delta["text"].as_str()
                            && !t.is_empty()
                        {
                            self.content.push_str(t);
                            deltas.push(StreamDelta::Content(t.to_string()));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = delta["thinking"].as_str()
                            && !t.is_empty()
                        {
                            self.reasoning.push_str(t);
                            deltas.push(StreamDelta::Reasoning(t.to_string()));
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(sig) = delta["signature"].as_str()
                            && !sig.is_empty()
                        {
                            self.reasoning_signature.push_str(sig);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta["partial_json"].as_str() {
                            let entry = self.tool_calls.entry(idx).or_default();
                            entry.arguments.push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                if let Some(idx) = event["index"].as_u64().map(|n| n as usize)
                    && !self.emitted_ready.contains(&idx)
                    && let Some(tc) = self.tool_calls.get(&idx)
                    && let Some(call) = build_ready_tool_call(tc, "toolu")
                {
                    self.emitted_ready.insert(idx);
                    deltas.push(StreamDelta::ToolCallReady(call));
                }
            }
            Some("error") => {
                let msg = event["error"]["message"]
                    .as_str()
                    .unwrap_or("Anthropic stream error")
                    .to_string();
                return Err(LlmError::Api {
                    status: 500,
                    body: msg,
                });
            }
            _ => {}
        }

        Ok(deltas)
    }

    pub fn finish(self) -> InferenceResponse {
        assemble_response(
            self.model,
            self.content,
            self.reasoning,
            (!self.reasoning_signature.is_empty()).then_some(self.reasoning_signature),
            self.tool_calls,
            "toolu",
            self.prompt_cache_hit_tokens,
            self.usage,
            self.finish_reason,
        )
    }
}

/// Normalize a Responses API `type == "reasoning"` output item into the minimal replayable shape
/// accepted in subsequent `/v1/responses` `input` arrays.
pub(crate) fn normalize_responses_reasoning_item(item: &Value) -> Option<Value> {
    if item["type"].as_str() != Some("reasoning") {
        return None;
    }
    let encrypted = item["encrypted_content"]
        .as_str()
        .filter(|s| !s.is_empty());
    let summary = item["summary"].as_array().cloned().unwrap_or_default();
    if encrypted.is_none() && summary.is_empty() {
        return None;
    }
    let mut obj = serde_json::json!({
        "type": "reasoning",
        "summary": summary,
    });
    if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) {
        obj["id"] = Value::String(id.to_string());
    }
    if let Some(enc) = encrypted {
        obj["encrypted_content"] = Value::String(enc.to_string());
    }
    Some(obj)
}

/// Extract readable summary text from a Responses API `reasoning` item's `summary` array.
pub(crate) fn extract_responses_reasoning_summary(item: &Value) -> String {
    let mut out = String::new();
    if let Some(arr) = item["summary"].as_array() {
        for part in arr {
            if let Some(t) = part["text"].as_str().filter(|s| !s.is_empty()) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
    }
    out
}

/// Incremental parser for OpenAI Responses API (`/v1/responses`) SSE frames.
///
/// Captures streaming text, reasoning summaries, encrypted reasoning items (serialized into
/// `reasoning_signature` for lossless multi-step replay), function calls (with immediate
/// `StreamDelta::ToolCallReady` dispatch), and prompt cache hit / token usage statistics.
#[derive(Debug, Default)]
pub struct ResponsesSseAccumulator {
    model: String,
    content: String,
    reasoning: String,
    reasoning_items: Vec<Value>,
    seen_reasoning_ids: HashSet<String>,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    item_id_to_index: HashMap<String, usize>,
    next_fallback_index: usize,
    emitted_ready: HashSet<usize>,
    prompt_cache_hit_tokens: Option<u32>,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
}

impl ResponsesSseAccumulator {
    pub fn new(default_model: impl Into<String>) -> Self {
        Self {
            model: default_model.into(),
            ..Self::default()
        }
    }

    fn resolve_tool_index(&mut self, output_index: Option<usize>, item_id: Option<&str>) -> usize {
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            if let Some(&idx) = self.item_id_to_index.get(id) {
                return idx;
            }
            let idx = output_index.unwrap_or_else(|| {
                let i = self.next_fallback_index;
                self.next_fallback_index += 1;
                i
            });
            self.item_id_to_index.insert(id.to_string(), idx);
            if idx >= self.next_fallback_index {
                self.next_fallback_index = idx + 1;
            }
            return idx;
        }
        let idx = output_index.unwrap_or_else(|| {
            let i = self.next_fallback_index;
            self.next_fallback_index += 1;
            i
        });
        if idx >= self.next_fallback_index {
            self.next_fallback_index = idx + 1;
        }
        idx
    }

    fn record_reasoning_item(&mut self, item: &Value) {
        if let Some(norm) = normalize_responses_reasoning_item(item) {
            if let Some(id) = norm["id"].as_str() {
                if !self.seen_reasoning_ids.insert(id.to_string()) {
                    return;
                }
            }
            self.reasoning_items.push(norm);
        }
        if self.reasoning.is_empty() {
            let sum = extract_responses_reasoning_summary(item);
            if !sum.is_empty() {
                self.reasoning = sum;
            }
        }
    }

    pub fn feed_sse_line(&mut self, line: &str) -> Result<Vec<StreamDelta>, LlmError> {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with(':')
            || trimmed.starts_with("event:")
            || trimmed.starts_with("id:")
        {
            return Ok(Vec::new());
        }
        let Some(data) = trimmed.strip_prefix("data:").map(str::trim) else {
            return Ok(Vec::new());
        };
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }

        let event: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Malformed(e.to_string()))?;
        let mut deltas = Vec::new();

        match event["type"].as_str() {
            Some("response.created" | "response.in_progress") => {
                if let Some(m) = event["response"]["model"].as_str()
                    && !m.is_empty()
                {
                    self.model = m.to_string();
                }
            }
            Some("response.output_text.delta") => {
                if let Some(delta) = event["delta"].as_str()
                    && !delta.is_empty()
                {
                    self.content.push_str(delta);
                    deltas.push(StreamDelta::Content(delta.to_string()));
                }
            }
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                if let Some(delta) = event["delta"].as_str()
                    && !delta.is_empty()
                {
                    self.reasoning.push_str(delta);
                    deltas.push(StreamDelta::Reasoning(delta.to_string()));
                }
            }
            Some("response.output_item.added") => {
                let item = &event["item"];
                if item["type"].as_str() == Some("function_call") {
                    let out_idx = event["output_index"].as_u64().map(|n| n as usize);
                    let item_id = item["id"].as_str();
                    let idx = self.resolve_tool_index(out_idx, item_id);
                    let entry = self.tool_calls.entry(idx).or_default();
                    if let Some(cid) = item["call_id"]
                        .as_str()
                        .or(item_id)
                        .filter(|s| !s.is_empty())
                    {
                        entry.id = cid.to_string();
                    }
                    if let Some(name) = item["name"].as_str().filter(|s| !s.is_empty()) {
                        entry.name = name.to_string();
                    }
                    if let Some(args) = item["arguments"].as_str().filter(|s| !s.is_empty()) {
                        entry.arguments.push_str(args);
                    }
                }
            }
            Some("response.function_call_arguments.delta") => {
                if let Some(delta) = event["delta"].as_str()
                    && !delta.is_empty()
                {
                    let out_idx = event["output_index"].as_u64().map(|n| n as usize);
                    let item_id = event["item_id"].as_str();
                    let idx = self.resolve_tool_index(out_idx, item_id);
                    let entry = self.tool_calls.entry(idx).or_default();
                    entry.arguments.push_str(delta);
                }
            }
            Some("response.function_call_arguments.done") => {
                let out_idx = event["output_index"].as_u64().map(|n| n as usize);
                let item_id = event["item_id"].as_str();
                let idx = self.resolve_tool_index(out_idx, item_id);
                let entry = self.tool_calls.entry(idx).or_default();
                if entry.arguments.is_empty()
                    && let Some(args) = event["arguments"].as_str()
                {
                    entry.arguments = args.to_string();
                }
                if entry.name.is_empty()
                    && let Some(name) = event["name"].as_str()
                {
                    entry.name = name.to_string();
                }
                if !self.emitted_ready.contains(&idx)
                    && let Some(call) = build_ready_tool_call(entry, "call")
                {
                    self.emitted_ready.insert(idx);
                    deltas.push(StreamDelta::ToolCallReady(call));
                }
            }
            Some("response.output_item.done") => {
                let item = &event["item"];
                match item["type"].as_str() {
                    Some("function_call") => {
                        let out_idx = event["output_index"].as_u64().map(|n| n as usize);
                        let item_id = item["id"].as_str();
                        let idx = self.resolve_tool_index(out_idx, item_id);
                        let entry = self.tool_calls.entry(idx).or_default();
                        if let Some(cid) = item["call_id"]
                            .as_str()
                            .or(item_id)
                            .filter(|s| !s.is_empty())
                        {
                            entry.id = cid.to_string();
                        }
                        if let Some(name) = item["name"].as_str().filter(|s| !s.is_empty()) {
                            entry.name = name.to_string();
                        }
                        if let Some(args) = item["arguments"].as_str()
                            && (entry.arguments.is_empty() || args.len() > entry.arguments.len())
                        {
                            entry.arguments = args.to_string();
                        }
                        if !self.emitted_ready.contains(&idx)
                            && let Some(call) = build_ready_tool_call(entry, "call")
                        {
                            self.emitted_ready.insert(idx);
                            deltas.push(StreamDelta::ToolCallReady(call));
                        }
                    }
                    Some("reasoning") => {
                        self.record_reasoning_item(item);
                    }
                    Some("message") => {
                        if self.content.is_empty()
                            && let Some(parts) = item["content"].as_array()
                        {
                            for part in parts {
                                if let Some(t) = part["text"].as_str()
                                    && !t.is_empty()
                                {
                                    self.content.push_str(t);
                                    deltas.push(StreamDelta::Content(t.to_string()));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some("response.completed" | "response.incomplete") => {
                let resp = &event["response"];
                if let Some(m) = resp["model"].as_str()
                    && !m.is_empty()
                {
                    self.model = m.to_string();
                }
                if let Some(st) = resp["status"].as_str() {
                    self.finish_reason = Some(st.to_string());
                }
                if let Some(arr) = resp["output"].as_array() {
                    for (pos, item) in arr.iter().enumerate() {
                        match item["type"].as_str() {
                            Some("reasoning") => self.record_reasoning_item(item),
                            Some("function_call") => {
                                let item_id = item["id"].as_str();
                                let idx = self.resolve_tool_index(Some(pos), item_id);
                                let entry = self.tool_calls.entry(idx).or_default();
                                if entry.id.is_empty()
                                    && let Some(cid) = item["call_id"].as_str().or(item_id)
                                {
                                    entry.id = cid.to_string();
                                }
                                if entry.name.is_empty()
                                    && let Some(name) = item["name"].as_str()
                                {
                                    entry.name = name.to_string();
                                }
                                if entry.arguments.is_empty()
                                    && let Some(args) = item["arguments"].as_str()
                                {
                                    entry.arguments = args.to_string();
                                }
                            }
                            Some("message") if self.content.is_empty() => {
                                if let Some(parts) = item["content"].as_array() {
                                    for part in parts {
                                        if let Some(t) = part["text"].as_str()
                                            && !t.is_empty()
                                        {
                                            self.content.push_str(t);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(hit) = extract_openai_cache_hit_tokens(&resp["usage"]) {
                    let hit_u32 = hit as u32;
                    self.prompt_cache_hit_tokens = Some(hit_u32);
                    deltas.push(StreamDelta::CacheHitTokens(hit_u32));
                }
                if let Some(usage) = parse_openai_usage(&resp["usage"]) {
                    self.usage = Some(usage);
                    deltas.push(StreamDelta::Usage(usage));
                }
            }
            Some("response.failed" | "error") => {
                let msg = event["response"]["error"]["message"]
                    .as_str()
                    .or_else(|| event["error"]["message"].as_str())
                    .or_else(|| event["message"].as_str())
                    .unwrap_or("OpenAI Responses stream error")
                    .to_string();
                return Err(LlmError::Api {
                    status: 500,
                    body: msg,
                });
            }
            _ => {}
        }

        Ok(deltas)
    }

    pub fn finish(self) -> InferenceResponse {
        let reasoning_sig = if self.reasoning_items.is_empty() {
            None
        } else {
            serde_json::to_string(&self.reasoning_items).ok()
        };
        assemble_response(
            self.model,
            self.content,
            self.reasoning,
            reasoning_sig,
            self.tool_calls,
            "call",
            self.prompt_cache_hit_tokens,
            self.usage,
            self.finish_reason,
        )
    }
}

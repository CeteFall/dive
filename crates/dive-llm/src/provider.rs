use crate::repair::repair_tool_arguments_json;
use crate::sse::{
    AnthropicSseAccumulator, ResponsesSseAccumulator, SseAccumulator,
    extract_openai_cache_hit_tokens, extract_responses_reasoning_summary,
    normalize_responses_reasoning_item, parse_anthropic_usage, parse_openai_usage,
};
use crate::{CompletionRequest, LlmError, ModelProvider, StreamDelta};
use async_trait::async_trait;
use base64::Engine as _;
use dive_proto::{
    FileAttachment, InferenceRequest, InferenceResponse, ModelRole, ProviderProtocol,
    ReasoningEffort, ToolCall,
};
use futures_lite::StreamExt;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_FILES_BETA: &str = "files-api-2025-04-14";
const MAX_INLINE_TEXT_FILE_CHARS: usize = 200_000;

#[derive(Debug, Clone)]
pub struct DeepSeekConfig {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub api_key: String,
    pub default_model: String,
    /// Optional provider-configured default `max_tokens` for completion requests when the
    /// caller does not pass an explicit per-request `max_tokens`.
    pub default_max_tokens: Option<u32>,
}

/// Model entry discovered from a provider's `/models` endpoint, including optional capability
/// metadata when reported by the upstream gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u32>,
}

/// Semantic alias for multi-provider configuration.
pub type ProviderConfig = DeepSeekConfig;

impl DeepSeekConfig {
    pub fn deepseek_api(api_key: impl Into<String>) -> Self {
        Self {
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: api_key.into(),
            default_model: "deepseek-reasoner".into(),
            default_max_tokens: None,
        }
    }

    pub fn custom(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        default_model: impl Into<String>,
    ) -> Self {
        Self {
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: base_url.into(),
            api_key: api_key.into(),
            default_model: default_model.into(),
            default_max_tokens: None,
        }
    }

    pub fn with_protocol(
        protocol: ProviderProtocol,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        default_model: impl Into<String>,
    ) -> Self {
        Self {
            protocol,
            base_url: base_url.into(),
            api_key: api_key.into(),
            default_model: default_model.into(),
            default_max_tokens: None,
        }
    }

    pub fn with_default_max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.default_max_tokens = max_tokens;
        self
    }
}

/// Multi-protocol model provider (DeepSeek-native OpenAI Chat Completions + Anthropic Messages API).
#[derive(Debug, Clone)]
pub struct DeepSeekProvider {
    config: DeepSeekConfig,
    http: reqwest::Client,
    /// Per-file cache of uploaded Files API IDs (`Some(file_id)` or `None` when rejected).
    uploaded_files: Arc<Mutex<HashMap<u64, Option<String>>>>,
    /// Set once a provider returns 404/405/501 for `/files` or rejects `file_id` references.
    files_api_unsupported: Arc<AtomicBool>,
    /// Set once a provider returns 400/404/405/501 for `/tools/search` so we fall back directly.
    tools_search_unsupported: Arc<AtomicBool>,
}

impl DeepSeekProvider {
    pub fn new(config: DeepSeekConfig) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            http,
            uploaded_files: Arc::new(Mutex::new(HashMap::new())),
            files_api_unsupported: Arc::new(AtomicBool::new(false)),
            tools_search_unsupported: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn send_post_with_retry(
        &self,
        url: &str,
        payload: &Value,
        extra_beta: Option<&str>,
    ) -> Result<reqwest::Response, LlmError> {
        let backoffs = [Duration::from_millis(500), Duration::from_millis(1500)];
        let mut attempt = 0usize;
        loop {
            let mut builder = self.apply_auth_headers(self.http.post(url));
            if let Some(beta) = extra_beta {
                builder = builder.header("anthropic-beta", beta);
            }
            let res = builder.json(payload).send().await;
            match res {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        return Ok(resp);
                    }
                    let code = status.as_u16();
                    let retryable = code == 429 || (500..=599).contains(&code);
                    if retryable && attempt < backoffs.len() {
                        tokio::time::sleep(backoffs[attempt]).await;
                        attempt += 1;
                        continue;
                    }
                    let body = resp.text().await.unwrap_or_default();
                    return Err(LlmError::Api { status: code, body });
                }
                Err(err) => {
                    if attempt < backoffs.len()
                        && (err.is_connect() || err.is_timeout() || err.is_request())
                    {
                        tokio::time::sleep(backoffs[attempt]).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(LlmError::Http(err));
                }
            }
        }
    }

    fn effective_model<'a>(&'a self, req: &'a CompletionRequest) -> &'a str {
        if req.model.trim().is_empty() {
            &self.config.default_model
        } else {
            &req.model
        }
    }

    fn is_deepseek_target(&self, req: &CompletionRequest) -> bool {
        self.config
            .base_url
            .to_ascii_lowercase()
            .contains("deepseek")
            || self
                .effective_model(req)
                .to_ascii_lowercase()
                .contains("deepseek")
    }

    fn openai_chat_completions_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    pub(crate) fn openai_responses_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/responses") {
            base.to_string()
        } else if let Some(stripped) = base.strip_suffix("/chat/completions") {
            format!("{stripped}/responses")
        } else if !has_url_path(base) {
            format!("{base}/v1/responses")
        } else {
            format!("{base}/responses")
        }
    }

    pub(crate) fn anthropic_messages_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/messages") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/messages")
        } else if base.ends_with("/anthropic") || !has_url_path(base) {
            format!("{base}/v1/messages")
        } else {
            format!("{base}/messages")
        }
    }

    pub(crate) fn files_endpoint_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/files") {
            return base.to_string();
        }
        let stripped = base
            .strip_suffix("/chat/completions")
            .or_else(|| base.strip_suffix("/responses"))
            .or_else(|| base.strip_suffix("/messages"))
            .unwrap_or(base);
        match self.config.protocol {
            ProviderProtocol::Anthropic => {
                if stripped.ends_with("/v1") {
                    format!("{stripped}/files")
                } else if stripped.ends_with("/anthropic") || !has_url_path(stripped) {
                    format!("{stripped}/v1/files")
                } else {
                    format!("{stripped}/files")
                }
            }
            ProviderProtocol::OpenAiCompatible
            | ProviderProtocol::OpenAiResponses
            | ProviderProtocol::Acp => {
                if !has_url_path(stripped) {
                    format!("{stripped}/v1/files")
                } else {
                    format!("{stripped}/files")
                }
            }
        }
    }

    async fn upload_file_to_provider(&self, file: &FileAttachment) -> Option<String> {
        if self.files_api_unsupported.load(Ordering::Relaxed)
            || self.config.api_key.trim().is_empty()
        {
            return None;
        }
        let key = file_cache_key(file);
        if let Ok(guard) = self.uploaded_files.lock()
            && let Some(cached) = guard.get(&key)
        {
            return cached.clone();
        }

        let bytes = base64::engine::general_purpose::STANDARD
            .decode(file.data_base64.trim())
            .ok()?;
        let boundary = format!("----dive-file-{key:016x}");
        let extra_fields: &[(&str, &str)] = match self.config.protocol {
            ProviderProtocol::OpenAiCompatible | ProviderProtocol::OpenAiResponses => {
                &[("purpose", "user_data")]
            }
            ProviderProtocol::Anthropic | ProviderProtocol::Acp => &[],
        };
        let body = build_multipart_upload(
            &boundary,
            extra_fields,
            &file.filename,
            &file.media_type,
            &bytes,
        );

        let url = self.files_endpoint_url();
        let mut req = self
            .apply_auth_headers(self.http.post(&url))
            .timeout(Duration::from_secs(30))
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            );
        if self.config.protocol == ProviderProtocol::Anthropic {
            req = req.header("anthropic-beta", ANTHROPIC_FILES_BETA);
        }

        let uploaded = match req.body(body).send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if (200..300).contains(&status) {
                    resp.text()
                        .await
                        .ok()
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                        .and_then(|v| v["id"].as_str().map(str::trim).map(ToOwned::to_owned))
                        .filter(|id| !id.is_empty())
                } else {
                    if matches!(status, 404 | 405 | 501) {
                        self.files_api_unsupported.store(true, Ordering::Relaxed);
                    }
                    None
                }
            }
            Err(_) => None,
        };

        if let Ok(mut guard) = self.uploaded_files.lock() {
            guard.insert(key, uploaded.clone());
        }
        uploaded
    }

    async fn prepare_request_files<'a>(
        &self,
        req: &'a CompletionRequest,
    ) -> Cow<'a, CompletionRequest> {
        let has_files = req.messages.iter().any(|m| !m.files.is_empty());
        if !has_files || self.files_api_unsupported.load(Ordering::Relaxed) {
            return Cow::Borrowed(req);
        }
        let mut cloned = req.clone();
        for msg in &mut cloned.messages {
            for file in &mut msg.files {
                if file.file_id.is_none() {
                    file.file_id = self.upload_file_to_provider(file).await;
                }
            }
        }
        Cow::Owned(cloned)
    }

    fn models_endpoint_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/models") {
            return base.to_string();
        }
        let stripped = base
            .strip_suffix("/chat/completions")
            .or_else(|| base.strip_suffix("/responses"))
            .or_else(|| base.strip_suffix("/messages"))
            .unwrap_or(base);
        if stripped.ends_with("/anthropic") || !has_url_path(stripped) {
            format!("{stripped}/v1/models")
        } else {
            format!("{stripped}/models")
        }
    }

    fn apply_auth_headers(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let key = self.config.api_key.trim();
        match self.config.protocol {
            ProviderProtocol::OpenAiCompatible | ProviderProtocol::OpenAiResponses => {
                if !key.is_empty() {
                    req = req.bearer_auth(key);
                }
            }
            ProviderProtocol::Anthropic => {
                req = req.header("anthropic-version", ANTHROPIC_VERSION);
                if !key.is_empty() {
                    req = req.header("x-api-key", key);
                }
            }
            ProviderProtocol::Acp => {}
        }
        req
    }

    /// Build a prefix-cache-stable OpenAI-compatible JSON payload.
    pub fn build_payload(&self, req: &CompletionRequest, stream: bool) -> Value {
        let mut messages = Vec::with_capacity(req.messages.len() + 1);
        if !req.system_prompt.is_empty() {
            messages.push(serde_json::json!({
                "role": "system",
                "content": req.system_prompt,
            }));
        }

        let is_deepseek = self.is_deepseek_target(req);

        for msg in &req.messages {
            let role = match msg.role {
                ModelRole::System => "system",
                ModelRole::User => "user",
                ModelRole::Assistant => "assistant",
                ModelRole::Tool => "tool",
            };
            let content_val = if msg.images.is_empty() && msg.files.is_empty() {
                if msg.role == ModelRole::Tool
                    && msg.is_error
                    && !msg.content.starts_with("[tool_error]")
                    && !msg.content.starts_with("[interrupted:")
                {
                    Value::String(format!("[tool_error]\n{}", msg.content))
                } else {
                    Value::String(msg.content.clone())
                }
            } else {
                let mut parts = Vec::with_capacity(msg.images.len() + msg.files.len() + 1);
                if !msg.content.is_empty() {
                    parts.push(serde_json::json!({ "type": "text", "text": msg.content }));
                }
                for img in &msg.images {
                    parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": { "url": img.as_data_url() }
                    }));
                }
                for file in &msg.files {
                    parts.push(build_openai_file_part(file));
                }
                Value::Array(parts)
            };
            let mut obj = serde_json::json!({ "role": role, "content": content_val });
            if let Some(rc) = &msg.reasoning_content
                && (!rc.is_empty() || is_deepseek)
            {
                obj["reasoning_content"] = Value::String(rc.clone());
            }
            if let Some(id) = &msg.tool_call_id {
                obj["tool_call_id"] = Value::String(id.clone());
            }
            if !msg.tool_calls.is_empty() {
                let tcs: Vec<Value> = msg
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": { "name": tc.name, "arguments": tc.arguments_json }
                        })
                    })
                    .collect();
                obj["tool_calls"] = Value::Array(tcs);
            }
            messages.push(obj);
        }

        let tools: Vec<Value> = req
            .tools
            .values()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();

        let mut payload = serde_json::json!({
            "model": self.effective_model(req),
            "messages": messages,
            "stream": stream,
        });

        if stream {
            payload["stream_options"] = serde_json::json!({ "include_usage": true });
        }
        if !tools.is_empty() {
            payload["tools"] = Value::Array(tools);
        }
        if req.enable_reasoning
            && let Some(effort_str) = req.reasoning_effort.as_api_str()
        {
            payload["reasoning_effort"] = Value::String(effort_str.to_string());
        }
        if let Some(max_tokens) = req.max_tokens.or(self.config.default_max_tokens) {
            payload["max_tokens"] = Value::from(max_tokens);
        }
        payload
    }

    /// Build an Anthropic / DeepSeek Messages API (`/v1/messages`) JSON payload with deterministic
    /// tool ordering, tool_use/tool_result block conversion, KV-cache stabilization, and
    /// protocol-appropriate extended thinking.
    pub fn build_anthropic_payload(&self, req: &CompletionRequest, stream: bool) -> Value {
        let is_deepseek = self.is_deepseek_target(req);

        let mut system_parts: Vec<String> = Vec::new();
        if !req.system_prompt.trim().is_empty() {
            system_parts.push(req.system_prompt.clone());
        }

        let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len());
        for msg in &req.messages {
            match msg.role {
                ModelRole::System => {
                    if !msg.content.trim().is_empty() {
                        system_parts.push(msg.content.clone());
                    }
                }
                ModelRole::User => {
                    let mut new_blocks: Vec<Value> =
                        Vec::with_capacity(msg.images.len() + msg.files.len() + 1);
                    for img in &msg.images {
                        new_blocks.push(serde_json::json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": img.media_type,
                                "data": img.data_base64,
                            }
                        }));
                    }
                    for file in &msg.files {
                        new_blocks.push(build_anthropic_file_block(file));
                    }
                    if !msg.content.is_empty() {
                        new_blocks.push(serde_json::json!({ "type": "text", "text": msg.content }));
                    }
                    // Coalesce consecutive user turns (Anthropic strictly requires alternating roles).
                    if let Some(last) = messages.last_mut()
                        && last["role"] == "user"
                    {
                        if let Some(prev_str) = last["content"].as_str().map(str::to_string) {
                            let mut merged = Vec::with_capacity(new_blocks.len() + 1);
                            if !prev_str.is_empty() {
                                merged
                                    .push(serde_json::json!({ "type": "text", "text": prev_str }));
                            }
                            merged.extend(new_blocks);
                            last["content"] = Value::Array(merged);
                        } else if let Some(arr) = last["content"].as_array_mut() {
                            arr.extend(new_blocks);
                        }
                    } else if msg.images.is_empty() && msg.files.is_empty() {
                        messages
                            .push(serde_json::json!({ "role": "user", "content": msg.content }));
                    } else {
                        messages.push(serde_json::json!({ "role": "user", "content": new_blocks }));
                    }
                }
                ModelRole::Assistant => {
                    // Pass back `thinking` blocks whenever we have the provider's cryptographic/session
                    // `signature` (preserving multi-step reasoning & prompt-cache prefix hits on
                    // official Anthropic Claude AND DeepSeek/ModelHub gateways), or for DeepSeek
                    // targets even when unsigned.
                    let rc_nonempty = msg.reasoning_content.as_deref().filter(|s| !s.is_empty());
                    let sig_nonempty = msg.reasoning_signature.as_deref().filter(|s| !s.is_empty());
                    let pass_thinking = if sig_nonempty.is_some() {
                        rc_nonempty.map(|rc| (rc, sig_nonempty))
                    } else if is_deepseek {
                        rc_nonempty.map(|rc| (rc, None))
                    } else {
                        None
                    };

                    if msg.tool_calls.is_empty() && pass_thinking.is_none() {
                        messages.push(
                            serde_json::json!({ "role": "assistant", "content": msg.content }),
                        );
                    } else {
                        let mut blocks = Vec::new();
                        if let Some((rc, sig)) = pass_thinking {
                            let mut tb = serde_json::json!({
                                "type": "thinking",
                                "thinking": rc,
                            });
                            if let Some(s) = sig {
                                tb["signature"] = Value::String(s.to_string());
                            }
                            blocks.push(tb);
                        }
                        if !msg.content.is_empty() {
                            blocks.push(serde_json::json!({ "type": "text", "text": msg.content }));
                        }
                        for tc in &msg.tool_calls {
                            let input_val: Value = serde_json::from_str(
                                &repair_tool_arguments_json(&tc.arguments_json),
                            )
                            .unwrap_or_else(|_| serde_json::json!({}));
                            let input_obj = if input_val.is_object() {
                                input_val
                            } else {
                                serde_json::json!({})
                            };
                            blocks.push(serde_json::json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.name,
                                "input": input_obj,
                            }));
                        }
                        messages
                            .push(serde_json::json!({ "role": "assistant", "content": blocks }));
                    }
                }
                ModelRole::Tool => {
                    let mut tool_result_block = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id.clone().unwrap_or_default(),
                        "content": msg.content,
                    });
                    if msg.is_error {
                        tool_result_block["is_error"] = Value::Bool(true);
                    }
                    let merged = if let Some(last) = messages.last_mut()
                        && last["role"] == "user"
                        && let Some(arr) = last["content"].as_array_mut()
                        && arr.first().and_then(|b| b["type"].as_str()) == Some("tool_result")
                    {
                        arr.push(tool_result_block.clone());
                        true
                    } else {
                        false
                    };
                    if !merged {
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": [tool_result_block],
                        }));
                    }
                }
            }
        }

        let mut tools: Vec<Value> = req
            .tools
            .values()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();

        // Standard Anthropic Claude requires explicit ephemeral cache breakpoints (`cache_control`)
        // on tools, system prompt, and recent conversation history to activate prompt caching.
        // DeepSeek uses automatic prefix KV caching and does not require `cache_control`.
        if !is_deepseek {
            if let Some(last_tool) = tools.last_mut() {
                last_tool["cache_control"] = serde_json::json!({ "type": "ephemeral" });
            }
            if messages.len() >= 2
                && let Some(last_user) = messages.iter_mut().rev().find(|m| m["role"] == "user")
            {
                apply_ephemeral_cache_control(&mut last_user["content"]);
            }
        }

        let effective_max_tokens = req.max_tokens.or(self.config.default_max_tokens);
        let (max_tokens, thinking_val, output_config_val) = if is_deepseek {
            // DeepSeek Messages protocol: `thinking: { type: "enabled" }` + `output_config.effort`,
            // with generous 64K default output budget unless configured otherwise.
            let max_tokens = effective_max_tokens.unwrap_or(65_536);
            if req.enable_reasoning && req.reasoning_effort != ReasoningEffort::Off {
                let effort = match req.reasoning_effort {
                    ReasoningEffort::Off => "low",
                    ReasoningEffort::Low => "low",
                    ReasoningEffort::Medium | ReasoningEffort::High => "high",
                    ReasoningEffort::Max => "max",
                };
                (
                    max_tokens,
                    Some(serde_json::json!({ "type": "enabled" })),
                    Some(serde_json::json!({ "effort": effort })),
                )
            } else {
                (
                    max_tokens,
                    Some(serde_json::json!({ "type": "disabled" })),
                    None,
                )
            }
        } else {
            let thinking_budget = if req.enable_reasoning {
                match req.reasoning_effort {
                    ReasoningEffort::Off => None,
                    ReasoningEffort::Low => Some(2048u32),
                    ReasoningEffort::Medium => Some(4096u32),
                    ReasoningEffort::High => Some(8192u32),
                    ReasoningEffort::Max => Some(16384u32),
                }
            } else {
                None
            };
            let max_tokens = if let Some(budget) = thinking_budget {
                effective_max_tokens
                    .unwrap_or(budget + 16_384)
                    .max(budget + 1024)
            } else {
                effective_max_tokens.unwrap_or(16_384)
            };
            let thinking = thinking_budget.map(|budget| {
                serde_json::json!({
                    "type": "enabled",
                    "budget_tokens": budget,
                })
            });
            (max_tokens, thinking, None)
        };

        let mut payload = serde_json::json!({
            "model": self.effective_model(req),
            "max_tokens": max_tokens,
            "messages": messages,
            "stream": stream,
        });

        if !system_parts.is_empty() {
            let joined = system_parts.join("\n\n");
            if is_deepseek {
                payload["system"] = Value::String(joined);
            } else {
                payload["system"] = serde_json::json!([{
                    "type": "text",
                    "text": joined,
                    "cache_control": { "type": "ephemeral" },
                }]);
            }
        }
        if !tools.is_empty() {
            payload["tools"] = Value::Array(tools);
        }
        if let Some(thinking) = thinking_val {
            payload["thinking"] = thinking;
        }
        if let Some(output_config) = output_config_val {
            payload["output_config"] = output_config;
        }
        payload
    }

    /// Build a prefix-cache-stable OpenAI Responses API (`/v1/responses`) JSON payload.
    ///
    /// Supports:
    /// - Deterministic `BTreeMap` tool ordering (`type: "function"` flat schema)
    /// - Encrypted reasoning item replay (`include: ["reasoning.encrypted_content"]`,
    ///   replaying serialized `type: "reasoning"` items stored in `reasoning_signature`)
    /// - Sticky `prompt_cache_key` for high KV-cache locality across multi-step turns
    /// - Concise `text: { "verbosity": "low" }` coding output discipline
    pub fn build_responses_payload(&self, req: &CompletionRequest, stream: bool) -> Value {
        let mut input: Vec<Value> = Vec::with_capacity(req.messages.len() + 3);

        // Place the stable system prompt as the leading `developer` message in `input` rather
        // than top-level `instructions` so Responses API prefix caching (OpenAI / Azure / gateways)
        // caches the full system prompt together with the conversation prefix on every step.
        if !req.system_prompt.trim().is_empty() {
            input.push(serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": req.system_prompt }],
            }));
        }

        for msg in &req.messages {
            match msg.role {
                ModelRole::System => {
                    if !msg.content.trim().is_empty() {
                        input.push(serde_json::json!({
                            "type": "message",
                            "role": "developer",
                            "content": [{ "type": "input_text", "text": msg.content }],
                        }));
                    }
                }
                ModelRole::User => {
                    if msg.images.is_empty() && msg.files.is_empty() {
                        input.push(serde_json::json!({
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": msg.content }],
                        }));
                    } else {
                        let mut parts = Vec::with_capacity(msg.images.len() + msg.files.len() + 1);
                        if !msg.content.is_empty() {
                            parts.push(serde_json::json!({
                                "type": "input_text",
                                "text": msg.content,
                            }));
                        }
                        for img in &msg.images {
                            parts.push(serde_json::json!({
                                "type": "input_image",
                                "image_url": img.as_data_url(),
                            }));
                        }
                        for file in &msg.files {
                            parts.push(build_responses_file_part(file));
                        }
                        input.push(serde_json::json!({
                            "type": "message",
                            "role": "user",
                            "content": parts,
                        }));
                    }
                }
                ModelRole::Assistant => {
                    if let Some(sig) = msg.reasoning_signature.as_deref()
                        && let Ok(parsed) = serde_json::from_str::<Value>(sig)
                    {
                        match parsed {
                            Value::Array(items) => {
                                for item in items {
                                    if let Some(norm) = normalize_responses_reasoning_item(&item) {
                                        input.push(norm);
                                    }
                                }
                            }
                            other => {
                                if let Some(norm) = normalize_responses_reasoning_item(&other) {
                                    input.push(norm);
                                }
                            }
                        }
                    }
                    if !msg.content.is_empty() {
                        input.push(serde_json::json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": msg.content }],
                        }));
                    }
                    for tc in &msg.tool_calls {
                        input.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": tc.id,
                            "name": tc.name,
                            "arguments": repair_tool_arguments_json(&tc.arguments_json),
                        }));
                    }
                }
                ModelRole::Tool => {
                    let output_str = if msg.is_error
                        && !msg.content.starts_with("[tool_error]")
                        && !msg.content.starts_with("[interrupted:")
                    {
                        format!("[tool_error]\n{}", msg.content)
                    } else {
                        msg.content.clone()
                    };
                    input.push(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": msg.tool_call_id.clone().unwrap_or_default(),
                        "output": output_str,
                    }));
                }
            }
        }

        let tools: Vec<Value> = req
            .tools
            .values()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })
            })
            .collect();

        let mut payload = serde_json::json!({
            "model": self.effective_model(req),
            "input": input,
            "stream": stream,
            "store": false,
            "text": { "verbosity": "low" },
        });

        if !tools.is_empty() {
            payload["tools"] = Value::Array(tools);
            payload["tool_choice"] = Value::String("auto".into());
            payload["parallel_tool_calls"] = Value::Bool(true);
        }
        if req.enable_reasoning {
            payload["include"] = serde_json::json!(["reasoning.encrypted_content"]);
            if let Some(effort_str) = req.reasoning_effort.as_api_str() {
                payload["reasoning"] = serde_json::json!({ "effort": effort_str });
            }
        }
        if let Some(cache_key) = req
            .prompt_cache_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            payload["prompt_cache_key"] = Value::String(cache_key.to_string());
        }
        if let Some(max_tokens) = req.max_tokens.or(self.config.default_max_tokens) {
            payload["max_output_tokens"] = Value::from(max_tokens);
        }
        payload
    }

    pub async fn run_inference_request(
        &self,
        req: &InferenceRequest,
    ) -> Result<InferenceResponse, LlmError> {
        let completion = CompletionRequest {
            model: req.model.clone(),
            system_prompt: String::new(),
            messages: req.messages.clone(),
            tools: BTreeMap::new(),
            enable_reasoning: req.enable_reasoning,
            reasoning_effort: if req.enable_reasoning {
                ReasoningEffort::Medium
            } else {
                ReasoningEffort::Off
            },
            max_tokens: req.max_tokens,
            prompt_cache_key: None,
        };
        self.complete(&completion).await
    }

    /// Query the provider's `/models` endpoint to dynamically discover available model IDs.
    pub async fn fetch_models(&self) -> Result<Vec<String>, LlmError> {
        Ok(self
            .fetch_models_with_metadata()
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect())
    }

    /// Query the provider's `/models` endpoint and extract optional capability metadata
    /// (`context_length`, `context_window`, `max_context_tokens`, `max_output_tokens`, etc.)
    /// whenever reported by the upstream gateway.
    pub async fn fetch_models_with_metadata(&self) -> Result<Vec<DiscoveredModel>, LlmError> {
        let url = self.models_endpoint_url();
        let resp = self
            .apply_auth_headers(self.http.get(&url))
            .timeout(Duration::from_secs(15))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(LlmError::Api {
                status: status.as_u16(),
                body,
            });
        }

        let parsed: Value =
            serde_json::from_str(&body).map_err(|e| LlmError::Malformed(e.to_string()))?;

        let extract_ctx = |item: &Value| -> Option<u64> {
            [
                item["context_window"].as_u64(),
                item["context_length"].as_u64(),
                item["max_context_tokens"].as_u64(),
                item["max_input_tokens"].as_u64(),
                item["input_token_limit"].as_u64(),
                item["max_model_len"].as_u64(),
                item["top_provider"]["context_length"].as_u64(),
                item["limits"]["context"].as_u64(),
            ]
            .into_iter()
            .flatten()
            .find(|&v| v >= 1024)
        };
        let extract_max_out = |item: &Value| -> Option<u32> {
            [
                item["max_output_tokens"].as_u64(),
                item["max_completion_tokens"].as_u64(),
                item["output_token_limit"].as_u64(),
                item["top_provider"]["max_completion_tokens"].as_u64(),
            ]
            .into_iter()
            .flatten()
            .find(|&v| v > 0 && v <= u32::MAX as u64)
            .map(|v| v as u32)
        };

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push_entry = |id: &str, item: &Value| {
            let trimmed = id.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(DiscoveredModel {
                    id: trimmed.to_string(),
                    context_window: extract_ctx(item),
                    max_output_tokens: extract_max_out(item),
                });
            }
        };

        if let Some(arr) = parsed["data"].as_array() {
            for item in arr {
                if let Some(id) = item["id"].as_str() {
                    push_entry(id, item);
                }
            }
        } else if let Some(arr) = parsed["models"].as_array() {
            for item in arr {
                if let Some(id) = item["id"].as_str().or_else(|| item["name"].as_str()) {
                    push_entry(id, item);
                }
            }
        } else if let Some(arr) = parsed.as_array() {
            for item in arr {
                if let Some(id) = item.as_str().or_else(|| item["id"].as_str()) {
                    push_entry(id, item);
                }
            }
        } else {
            return Err(LlmError::Malformed(
                "response JSON did not contain a `data` or `models` array".into(),
            ));
        }

        Ok(out)
    }

    async fn send_completion_post(
        &self,
        req: &CompletionRequest,
        stream: bool,
    ) -> Result<reqwest::Response, LlmError> {
        if self.config.protocol == ProviderProtocol::Acp {
            return Err(LlmError::Api {
                status: 400,
                body: "ACP providers execute via dive-acp stdio JSON-RPC, not HTTP completions"
                    .into(),
            });
        }
        let prepared = self.prepare_request_files(req).await;
        let uses_file_ids = request_uses_file_ids(&prepared);
        let build = |r: &CompletionRequest| match self.config.protocol {
            ProviderProtocol::OpenAiCompatible | ProviderProtocol::Acp => (
                self.openai_chat_completions_url(),
                self.build_payload(r, stream),
            ),
            ProviderProtocol::OpenAiResponses => (
                self.openai_responses_url(),
                self.build_responses_payload(r, stream),
            ),
            ProviderProtocol::Anthropic => (
                self.anthropic_messages_url(),
                self.build_anthropic_payload(r, stream),
            ),
        };
        let (url, payload) = build(&prepared);
        let beta = (self.config.protocol == ProviderProtocol::Anthropic && uses_file_ids)
            .then_some(ANTHROPIC_FILES_BETA);
        match self.send_post_with_retry(&url, &payload, beta).await {
            Ok(resp) => Ok(resp),
            Err(LlmError::Api { status, .. })
                if uses_file_ids && matches!(status, 400 | 404 | 422) =>
            {
                // Provider accepted `/files` upload (or had a stale file_id) but rejected
                // `file_id` blocks in chat/messages — disable Files API and retry inline once.
                self.files_api_unsupported.store(true, Ordering::Relaxed);
                let mut inline_req = prepared.into_owned();
                for msg in &mut inline_req.messages {
                    for f in &mut msg.files {
                        f.file_id = None;
                    }
                }
                let (retry_url, retry_payload) = build(&inline_req);
                self.send_post_with_retry(&retry_url, &retry_payload, None)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    /// Execute a streaming request across either OpenAI-compatible or Anthropic Messages protocol.
    pub async fn complete_streaming<F>(
        &self,
        req: &CompletionRequest,
        mut on_delta: F,
    ) -> Result<InferenceResponse, LlmError>
    where
        F: FnMut(StreamDelta) + Send,
    {
        let resp = self.send_completion_post(req, true).await?;

        match self.config.protocol {
            ProviderProtocol::OpenAiCompatible => {
                let mut acc = SseAccumulator::new(self.effective_model(req));
                drain_sse_stream(resp, |line| acc.feed_sse_line(line), &mut on_delta).await?;
                Ok(acc.finish())
            }
            ProviderProtocol::OpenAiResponses => {
                let mut acc = ResponsesSseAccumulator::new(self.effective_model(req));
                drain_sse_stream(resp, |line| acc.feed_sse_line(line), &mut on_delta).await?;
                Ok(acc.finish())
            }
            ProviderProtocol::Anthropic => {
                let mut acc = AnthropicSseAccumulator::new(self.effective_model(req));
                drain_sse_stream(resp, |line| acc.feed_sse_line(line), &mut on_delta).await?;
                Ok(acc.finish())
            }
            ProviderProtocol::Acp => Err(LlmError::Api {
                status: 400,
                body: "ACP providers execute via dive-acp stdio JSON-RPC, not HTTP completions"
                    .into(),
            }),
        }
    }

    async fn complete_openai(
        &self,
        req: &CompletionRequest,
    ) -> Result<InferenceResponse, LlmError> {
        let resp = self.send_completion_post(req, false).await?;
        let body = resp.text().await?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|e| LlmError::Malformed(e.to_string()))?;

        let choice = parsed["choices"]
            .get(0)
            .ok_or_else(|| LlmError::Malformed("missing choices[0]".into()))?;
        let message = &choice["message"];

        let content = message["content"].as_str().unwrap_or_default().to_string();
        let reasoning_content = message["reasoning_content"]
            .as_str()
            .or_else(|| message["reasoning"].as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let tool_calls = message["tool_calls"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|tc| {
                        let id = tc["id"].as_str()?.to_string();
                        let name = tc["function"]["name"].as_str()?.to_string();
                        let raw_args = tc["function"]["arguments"].as_str().unwrap_or("{}");
                        Some(ToolCall {
                            id,
                            name,
                            arguments_json: repair_tool_arguments_json(raw_args),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let prompt_cache_hit_tokens =
            extract_openai_cache_hit_tokens(&parsed["usage"]).map(|n| n as u32);
        let usage = parse_openai_usage(&parsed["usage"]);

        let finish_reason = choice["finish_reason"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        Ok(InferenceResponse {
            model: parsed["model"]
                .as_str()
                .unwrap_or_else(|| self.effective_model(req))
                .to_string(),
            content,
            reasoning_content,
            reasoning_signature: None,
            tool_calls,
            prompt_cache_hit_tokens,
            usage,
            finish_reason,
        })
    }

    async fn complete_responses(
        &self,
        req: &CompletionRequest,
    ) -> Result<InferenceResponse, LlmError> {
        let resp = self.send_completion_post(req, false).await?;
        let body = resp.text().await?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|e| LlmError::Malformed(e.to_string()))?;

        let mut content = String::new();
        let mut reasoning = String::new();
        let mut reasoning_items: Vec<Value> = Vec::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();

        if let Some(output) = parsed["output"].as_array() {
            for item in output {
                match item["type"].as_str() {
                    Some("reasoning") => {
                        if let Some(norm) = normalize_responses_reasoning_item(item) {
                            reasoning_items.push(norm);
                        }
                        let sum = extract_responses_reasoning_summary(item);
                        if !sum.is_empty() {
                            if !reasoning.is_empty() {
                                reasoning.push('\n');
                            }
                            reasoning.push_str(&sum);
                        }
                    }
                    Some("message") => {
                        if let Some(parts) = item["content"].as_array() {
                            for part in parts {
                                if let Some(t) = part["text"].as_str() {
                                    content.push_str(t);
                                }
                            }
                        }
                    }
                    Some("function_call") => {
                        if let Some(name) = item["name"].as_str().filter(|s| !s.is_empty()) {
                            let id = item["call_id"]
                                .as_str()
                                .or_else(|| item["id"].as_str())
                                .unwrap_or("call_0")
                                .to_string();
                            let raw_args = item["arguments"].as_str().unwrap_or("{}");
                            tool_calls.push(ToolCall {
                                id,
                                name: name.to_string(),
                                arguments_json: repair_tool_arguments_json(raw_args),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        if content.is_empty()
            && let Some(ot) = parsed["output_text"].as_str()
        {
            content.push_str(ot);
        }

        let prompt_cache_hit_tokens =
            extract_openai_cache_hit_tokens(&parsed["usage"]).map(|n| n as u32);
        let usage = parse_openai_usage(&parsed["usage"]);
        let reasoning_signature = (!reasoning_items.is_empty())
            .then(|| serde_json::to_string(&reasoning_items).ok())
            .flatten();

        Ok(InferenceResponse {
            model: parsed["model"]
                .as_str()
                .unwrap_or_else(|| self.effective_model(req))
                .to_string(),
            content,
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            reasoning_signature,
            tool_calls,
            prompt_cache_hit_tokens,
            usage,
            finish_reason: parsed["status"].as_str().map(ToOwned::to_owned),
        })
    }

    async fn complete_anthropic(
        &self,
        req: &CompletionRequest,
    ) -> Result<InferenceResponse, LlmError> {
        let resp = self.send_completion_post(req, false).await?;
        let body = resp.text().await?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|e| LlmError::Malformed(e.to_string()))?;

        let mut content = String::new();
        let mut reasoning = String::new();
        let mut reasoning_signature = String::new();
        let mut tool_calls = Vec::new();

        if let Some(blocks) = parsed["content"].as_array() {
            for block in blocks {
                match block["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = block["text"].as_str() {
                            content.push_str(t);
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = block["thinking"].as_str() {
                            reasoning.push_str(t);
                        }
                        if let Some(sig) = block["signature"].as_str()
                            && !sig.is_empty()
                        {
                            reasoning_signature.push_str(sig);
                        }
                    }
                    Some("tool_use") => {
                        let id = block["id"].as_str().unwrap_or_default().to_string();
                        let name = block["name"].as_str().unwrap_or_default().to_string();
                        if !name.is_empty() {
                            let input_json = serde_json::to_string(&block["input"])
                                .unwrap_or_else(|_| "{}".into());
                            tool_calls.push(ToolCall {
                                id: if id.is_empty() {
                                    format!("toolu_{name}")
                                } else {
                                    id
                                },
                                name,
                                arguments_json: input_json,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        let prompt_cache_hit_tokens = parsed["usage"]["cache_read_input_tokens"]
            .as_u64()
            .map(|n| n as u32);
        let usage = parse_anthropic_usage(&parsed["usage"]);

        let finish_reason = parsed["stop_reason"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        Ok(InferenceResponse {
            model: parsed["model"]
                .as_str()
                .unwrap_or_else(|| self.effective_model(req))
                .to_string(),
            content,
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            reasoning_signature: (!reasoning_signature.is_empty()).then_some(reasoning_signature),
            tool_calls,
            prompt_cache_hit_tokens,
            usage,
            finish_reason,
        })
    }
}

fn file_cache_key(file: &FileAttachment) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    file.filename.hash(&mut h);
    file.media_type.hash(&mut h);
    file.data_base64.len().hash(&mut h);
    file.data_base64.hash(&mut h);
    h.finish()
}

fn request_uses_file_ids(req: &CompletionRequest) -> bool {
    req.messages
        .iter()
        .any(|m| m.files.iter().any(|f| f.file_id.is_some()))
}

fn decode_text_file(file: &FileAttachment) -> Option<String> {
    if file.is_pdf() {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(file.data_base64.trim())
        .ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    if !file.is_text_like()
        && text
            .chars()
            .take(512)
            .filter(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            .count()
            > 8
    {
        return None;
    }
    if text.chars().count() > MAX_INLINE_TEXT_FILE_CHARS {
        let clipped: String = text.chars().take(MAX_INLINE_TEXT_FILE_CHARS).collect();
        Some(format!(
            "{clipped}\n... [truncated after {MAX_INLINE_TEXT_FILE_CHARS} chars]"
        ))
    } else {
        Some(text)
    }
}

fn format_inline_file_text(file: &FileAttachment, text: &str) -> String {
    format!(
        "[Attached file: {} ({}, {} bytes)]\n```\n{}\n```",
        file.filename, file.media_type, file.size_bytes, text
    )
}

fn build_responses_file_part(file: &FileAttachment) -> Value {
    if let Some(ref fid) = file.file_id {
        return serde_json::json!({
            "type": "input_file",
            "file_id": fid,
        });
    }
    if let Some(text) = decode_text_file(file) {
        return serde_json::json!({
            "type": "input_text",
            "text": format_inline_file_text(file, &text),
        });
    }
    serde_json::json!({
        "type": "input_file",
        "filename": file.filename,
        "file_data": file.as_data_url(),
    })
}

fn build_openai_file_part(file: &FileAttachment) -> Value {
    if let Some(ref fid) = file.file_id {
        return serde_json::json!({
            "type": "file",
            "file": { "file_id": fid }
        });
    }
    if let Some(text) = decode_text_file(file) {
        return serde_json::json!({
            "type": "text",
            "text": format_inline_file_text(file, &text)
        });
    }
    serde_json::json!({
        "type": "file",
        "file": {
            "filename": file.filename,
            "file_data": file.as_data_url(),
        }
    })
}

fn build_anthropic_file_block(file: &FileAttachment) -> Value {
    if let Some(ref fid) = file.file_id {
        return serde_json::json!({
            "type": "document",
            "source": {
                "type": "file",
                "file_id": fid,
            },
            "title": file.filename,
        });
    }
    if file.is_pdf() {
        return serde_json::json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": "application/pdf",
                "data": file.data_base64,
            },
            "title": file.filename,
        });
    }
    if let Some(text) = decode_text_file(file) {
        return serde_json::json!({
            "type": "text",
            "text": format_inline_file_text(file, &text),
        });
    }
    serde_json::json!({
        "type": "text",
        "text": format!(
            "[Attached binary file: {} ({}, {} bytes) — provider does not support Files API upload]",
            file.filename, file.media_type, file.size_bytes
        ),
    })
}

fn build_multipart_upload(
    boundary: &str,
    extra_fields: &[(&str, &str)],
    filename: &str,
    media_type: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let safe_name = filename.replace(['"', '\r', '\n'], "_");
    let safe_mime = media_type.replace(['\r', '\n'], "");
    let mut body = Vec::with_capacity(bytes.len() + 512);
    for (k, v) in extra_fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: {safe_mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn has_url_path(url: &str) -> bool {
    let rest = url.split_once("://").map(|(_, after)| after).unwrap_or(url);
    rest.contains('/')
}

fn apply_ephemeral_cache_control(content: &mut Value) {
    if let Some(arr) = content.as_array_mut() {
        if let Some(last_block) = arr.last_mut()
            && last_block.is_object()
        {
            last_block["cache_control"] = serde_json::json!({ "type": "ephemeral" });
        }
    } else if let Some(text) = content.as_str().map(str::to_string)
        && !text.is_empty()
    {
        *content = serde_json::json!([{
            "type": "text",
            "text": text,
            "cache_control": { "type": "ephemeral" },
        }]);
    }
}

async fn drain_sse_stream<Feed, Emit>(
    resp: reqwest::Response,
    mut feed: Feed,
    on_delta: &mut Emit,
) -> Result<(), LlmError>
where
    Feed: FnMut(&str) -> Result<Vec<StreamDelta>, LlmError>,
    Emit: FnMut(StreamDelta),
{
    // Amortized O(n) byte-level line framing (avoids per-line String::drain shifts and
    // preserves multi-byte UTF-8 characters split across TCP chunks).
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut head: usize = 0;
    let mut byte_stream = resp.bytes_stream();

    while let Some(chunk) = byte_stream.next().await {
        let bytes = chunk?;
        buf.extend_from_slice(&bytes);
        while let Some(rel) = buf[head..].iter().position(|&b| b == b'\n') {
            let line_end = head + rel;
            let raw_line = &buf[head..line_end];
            head = line_end + 1;
            let line_cow = String::from_utf8_lossy(raw_line);
            let line = line_cow.trim();
            for delta in feed(line)? {
                on_delta(delta);
            }
        }
        if head == buf.len() {
            buf.clear();
            head = 0;
        } else if head >= 4096 {
            buf.drain(..head);
            head = 0;
        }
    }
    if head < buf.len() {
        let tail = String::from_utf8_lossy(&buf[head..]);
        let trimmed = tail.trim();
        if !trimmed.is_empty() {
            for delta in feed(trimmed)? {
                on_delta(delta);
            }
        }
    }
    Ok(())
}

impl DeepSeekProvider {
    async fn web_search_impl(&self, query: &str, count: usize) -> Result<String, LlmError> {
        let q = query.trim();
        if q.is_empty() {
            return Err(LlmError::Malformed("search query must not be empty".into()));
        }
        let is_deepseek = self
            .config
            .base_url
            .to_ascii_lowercase()
            .contains("deepseek")
            || self
                .config
                .default_model
                .to_ascii_lowercase()
                .contains("deepseek");
        let can_fallback_deepseek =
            self.config.protocol == ProviderProtocol::OpenAiCompatible || is_deepseek;
        if can_fallback_deepseek && self.tools_search_unsupported.load(Ordering::Relaxed) {
            return self.web_search_via_deepseek_server_tool(q).await;
        }

        let base = self.config.base_url.trim_end_matches('/');
        let tools_url = format!("{base}/tools/search");
        let payload = serde_json::json!({
            "query": q.chars().take(512).collect::<String>(),
            "count": count.clamp(1, 20),
        });
        let mut req = self
            .http
            .post(&tools_url)
            .timeout(Duration::from_secs(15))
            .json(&payload);
        if !self.config.api_key.trim().is_empty() {
            req = req.bearer_auth(&self.config.api_key);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let body = resp.text().await?;

        if (200..300).contains(&status) {
            return Ok(format_search_results_json(&body));
        }

        // If upstream proxy doesn't expose `/tools/search` (400/404/405/501) on OpenAI-compatible
        // or DeepSeek endpoints (including LiteLLM gateways configured with Anthropic protocol),
        // cache that result and fall back cleanly to DeepSeek's native `deepseek_web_search`.
        if matches!(status, 400 | 404 | 405 | 501) && can_fallback_deepseek {
            self.tools_search_unsupported.store(true, Ordering::Relaxed);
            return self.web_search_via_deepseek_server_tool(q).await;
        }
        Err(LlmError::Api { status, body })
    }

    async fn web_search_via_deepseek_server_tool(&self, query: &str) -> Result<String, LlmError> {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let payload = serde_json::json!({
            "model": self.config.default_model,
            "stream": false,
            "tools": [
                { "type": "deepseek_web_search", "name": "deepseek_web_search" }
            ],
            "messages": [
                {
                    "role": "system",
                    "content": "Use `deepseek_web_search` to search the web for the user's query and return concise, factual findings with exact source URLs."
                },
                {
                    "role": "user",
                    "content": query
                }
            ]
        });
        let mut req = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(45))
            .json(&payload);
        if !self.config.api_key.trim().is_empty() {
            req = req.bearer_auth(&self.config.api_key);
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                LlmError::Malformed("web_search timed out after 45s".into())
            } else {
                LlmError::Http(e)
            }
        })?;
        let status = resp.status().as_u16();
        let body = resp.text().await?;
        if !(200..300).contains(&status) {
            return Err(LlmError::Api { status, body });
        }
        let parsed: Value =
            serde_json::from_str(&body).map_err(|e| LlmError::Malformed(e.to_string()))?;
        let msg = &parsed["choices"][0]["message"];
        let mut out = msg["content"].as_str().unwrap_or("").trim().to_string();
        if let Some(ann) = msg["annotations"].as_array() {
            let mut urls = Vec::new();
            for item in ann {
                let u = item["url"]
                    .as_str()
                    .or_else(|| item["url_citation"]["url"].as_str());
                let title = item["title"]
                    .as_str()
                    .or_else(|| item["url_citation"]["title"].as_str())
                    .unwrap_or("");
                if let Some(u) = u {
                    if title.is_empty() {
                        urls.push(format!("- {u}"));
                    } else {
                        urls.push(format!("- [{title}]({u})"));
                    }
                }
            }
            if !urls.is_empty() {
                out.push_str("\n\nSources:\n");
                out.push_str(&urls.join("\n"));
            }
        }
        if out.is_empty() {
            Ok("No search results returned.".into())
        } else {
            Ok(out)
        }
    }

    async fn web_fetch_impl(&self, url: &str) -> Result<String, LlmError> {
        let trimmed = url.trim();
        if !(trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            || trimmed.chars().any(char::is_whitespace)
        {
            return Err(LlmError::Malformed(
                "url must be a valid http:// or https:// URI".into(),
            ));
        }

        let base = self.config.base_url.trim_end_matches('/');
        let tools_url = format!("{base}/tools/fetch");
        let mut req = self
            .http
            .post(&tools_url)
            .json(&serde_json::json!({ "url": trimmed }));
        if !self.config.api_key.trim().is_empty() {
            req = req.bearer_auth(&self.config.api_key);
        }
        if let Ok(resp) = req.send().await {
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                let body = resp.text().await?;
                return Ok(format_fetch_result(&body));
            }
            if !matches!(status, 400 | 404 | 405 | 501) {
                let body = resp.text().await.unwrap_or_default();
                return Err(LlmError::Api { status, body });
            }
        }

        // Direct HTTP GET fallback for non-DeepSeek providers or proxies without `/tools/fetch`.
        let resp = self
            .http
            .get(trimmed)
            .header("User-Agent", "Dive/0.1")
            .header(
                "Accept",
                "text/html, application/json, text/plain;q=0.9, */*;q=0.8",
            )
            .timeout(Duration::from_secs(45))
            .send()
            .await?;
        let status = resp.status().as_u16();
        let is_html = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("html"));
        let bytes = resp.bytes().await?;
        let capped = &bytes[..bytes.len().min(512 * 1024)];
        let text = String::from_utf8_lossy(capped);
        if !(200..300).contains(&status) {
            return Err(LlmError::Api {
                status,
                body: text.chars().take(400).collect(),
            });
        }
        if is_html {
            Ok(html_to_plain_text(&text))
        } else {
            Ok(text.into_owned())
        }
    }
}

fn format_search_results_json(body: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return body.trim().to_string();
    };
    let Some(results) = val["results"]
        .as_array()
        .or_else(|| val["data"].as_array())
        .or_else(|| val.as_array())
    else {
        return body.trim().to_string();
    };
    if results.is_empty() {
        return "No search results found.".into();
    }
    let mut lines = Vec::with_capacity(results.len());
    for (idx, item) in results.iter().enumerate() {
        let title = item["title"].as_str().unwrap_or("(untitled)");
        let url = item["url"].as_str().unwrap_or("");
        let snippet = item["summary"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| item["snippet"].as_str().filter(|s| !s.trim().is_empty()))
            .or_else(|| item["content"].as_str().filter(|s| !s.trim().is_empty()))
            .unwrap_or("");
        let mut entry = format!("{}. {title}", idx + 1);
        if !url.is_empty() {
            entry.push_str(&format!("\n   URL: {url}"));
        }
        if !snippet.is_empty() {
            let clipped: String = snippet.trim().chars().take(1200).collect();
            entry.push_str(&format!("\n   {clipped}"));
        }
        lines.push(entry);
    }
    lines.join("\n\n")
}

fn format_fetch_result(body: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return body.trim().to_string();
    };
    let title = val["title"].as_str().unwrap_or("").trim();
    let content = val["content"]
        .as_str()
        .or_else(|| val["markdown"].as_str())
        .or_else(|| val["text"].as_str())
        .unwrap_or("")
        .trim();
    if content.is_empty() {
        return body.trim().to_string();
    }
    if title.is_empty() {
        content.to_string()
    } else {
        format!("# {title}\n\n{content}")
    }
}

fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut skip_tag: Option<&'static str> = None;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut slice_end = html.len().min(i + 24);
            while slice_end > i && !html.is_char_boundary(slice_end) {
                slice_end -= 1;
            }
            let rest_lower = html[i..slice_end].to_ascii_lowercase();
            if let Some(tag) = skip_tag {
                let close = format!("</{tag}");
                if rest_lower.starts_with(&close) {
                    skip_tag = None;
                }
            } else if rest_lower.starts_with("<script") {
                skip_tag = Some("script");
            } else if rest_lower.starts_with("<style") {
                skip_tag = Some("style");
            } else if rest_lower.starts_with("<svg") {
                skip_tag = Some("svg");
            } else if rest_lower.starts_with("<noscript") {
                skip_tag = Some("noscript");
            } else if !out.ends_with('\n')
                && (rest_lower.starts_with("<br")
                    || rest_lower.starts_with("<p")
                    || rest_lower.starts_with("</p")
                    || rest_lower.starts_with("<div")
                    || rest_lower.starts_with("</div")
                    || rest_lower.starts_with("<li")
                    || rest_lower.starts_with("<h")
                    || rest_lower.starts_with("<tr"))
            {
                out.push('\n');
            }
            while i < bytes.len() && bytes[i] != b'>' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        if skip_tag.is_some() {
            i += 1;
            continue;
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let mut cleaned_lines = Vec::new();
    for line in decoded.lines() {
        let t = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !t.is_empty() {
            cleaned_lines.push(t);
        }
    }
    cleaned_lines.join("\n")
}

#[async_trait]
impl ModelProvider for DeepSeekProvider {
    async fn complete(&self, req: &CompletionRequest) -> Result<InferenceResponse, LlmError> {
        match self.config.protocol {
            ProviderProtocol::OpenAiCompatible => self.complete_openai(req).await,
            ProviderProtocol::OpenAiResponses => self.complete_responses(req).await,
            ProviderProtocol::Anthropic => self.complete_anthropic(req).await,
            ProviderProtocol::Acp => Err(LlmError::Api {
                status: 400,
                body: "ACP providers execute via dive-acp stdio JSON-RPC, not HTTP completions"
                    .into(),
            }),
        }
    }

    async fn complete_stream(
        &self,
        req: &CompletionRequest,
        on_delta: &(dyn Fn(StreamDelta) + Send + Sync),
    ) -> Result<InferenceResponse, LlmError> {
        self.complete_streaming(req, on_delta).await
    }

    async fn web_search(&self, query: &str, count: usize) -> Result<String, LlmError> {
        self.web_search_impl(query, count).await
    }

    async fn web_fetch(&self, url: &str) -> Result<String, LlmError> {
        self.web_fetch_impl(url).await
    }
}

use async_trait::async_trait;
use dive_proto::{
    InferenceMessage, InferenceRequest, InferenceResponse, ModelRole, ProviderProtocol,
    ReasoningEffort, ToolCall,
};
use futures_lite::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use thiserror::Error;

const ANTHROPIC_VERSION: &str = "2023-06-01";

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("provider returned error ({status}): {body}")]
    Api { status: u16, body: String },
    #[error("malformed response: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<InferenceMessage>,
    /// BTreeMap guarantees deterministic key ordering so DeepSeek prefix cache stays warm.
    pub tools: BTreeMap<String, ToolSchema>,
    pub enable_reasoning: bool,
    pub reasoning_effort: ReasoningEffort,
    pub max_tokens: Option<u32>,
}

/// Incremental deltas emitted while streaming a model response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDelta {
    Reasoning(String),
    Content(String),
    CacheHitTokens(u32),
}

#[async_trait]
pub trait ModelProvider: Send + Sync {
    async fn complete(&self, req: &CompletionRequest) -> Result<InferenceResponse, LlmError>;

    async fn complete_stream(
        &self,
        req: &CompletionRequest,
        on_delta: &(dyn Fn(StreamDelta) + Send + Sync),
    ) -> Result<InferenceResponse, LlmError> {
        let resp = self.complete(req).await?;
        if let Some(ref r) = resp.reasoning_content {
            if !r.is_empty() {
                on_delta(StreamDelta::Reasoning(r.clone()));
            }
        }
        if !resp.content.is_empty() {
            on_delta(StreamDelta::Content(resp.content.clone()));
        }
        Ok(resp)
    }
}

#[derive(Debug, Clone)]
pub struct DeepSeekConfig {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub api_key: String,
    pub default_model: String,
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
        }
    }
}

/// Multi-protocol model provider (DeepSeek-native OpenAI Chat Completions + Anthropic Messages API)
/// with:
/// 1. Stable prefix & deterministic tool ordering for maximum prompt cache hits.
/// 2. Multi-turn reasoning hygiene (never re-sends stale `reasoning_content`).
/// 3. Tolerant tool-call JSON repair for open-weight self-hosted servers (vLLM/SGLang/Ollama).
/// 4. Native SSE streaming support for reasoning/thinking, content, and streamed tool calls.
/// 5. Dynamic `/models` endpoint discovery across OpenAI-compatible and Anthropic providers.
#[derive(Debug, Clone)]
pub struct DeepSeekProvider {
    config: DeepSeekConfig,
    http: reqwest::Client,
}

impl DeepSeekProvider {
    pub fn new(config: DeepSeekConfig) -> Self {
        Self {
            config,
            http: reqwest::Client::new(),
        }
    }

    fn effective_model<'a>(&'a self, req: &'a CompletionRequest) -> &'a str {
        if req.model.trim().is_empty() {
            &self.config.default_model
        } else {
            &req.model
        }
    }

    fn openai_chat_completions_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    fn anthropic_messages_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/messages") {
            base.to_string()
        } else {
            format!("{base}/messages")
        }
    }

    fn models_endpoint_url(&self) -> String {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.ends_with("/models") {
            return base.to_string();
        }
        let stripped = base
            .strip_suffix("/chat/completions")
            .or_else(|| base.strip_suffix("/messages"))
            .unwrap_or(base);
        format!("{stripped}/models")
    }

    fn apply_auth_headers(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let key = self.config.api_key.trim();
        match self.config.protocol {
            ProviderProtocol::OpenAiCompatible => {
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

        let is_deepseek = self
            .config
            .base_url
            .to_ascii_lowercase()
            .contains("deepseek");

        // DeepSeek best practice: only send clean role/content/tool_call_id; omit prior reasoning.
        for msg in &req.messages {
            let role = match msg.role {
                ModelRole::System => "system",
                ModelRole::User => "user",
                ModelRole::Assistant => "assistant",
                ModelRole::Tool => "tool",
            };
            let content_val = if msg.images.is_empty() {
                Value::String(msg.content.clone())
            } else {
                let mut parts = Vec::with_capacity(msg.images.len() + 1);
                if !msg.content.is_empty() {
                    parts.push(serde_json::json!({
                        "type": "text",
                        "text": msg.content,
                    }));
                }
                for img in &msg.images {
                    parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {
                            "url": img.as_data_url(),
                        }
                    }));
                }
                Value::Array(parts)
            };
            let mut obj = serde_json::json!({
                "role": role,
                "content": content_val,
            });
            if let Some(rc) = &msg.reasoning_content {
                if !rc.is_empty() || is_deepseek {
                    obj["reasoning_content"] = Value::String(rc.clone());
                }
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
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments_json,
                            }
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
        if req.enable_reasoning {
            if let Some(effort_str) = req.reasoning_effort.as_api_str() {
                payload["reasoning_effort"] = Value::String(effort_str.to_string());
            }
        }
        if let Some(max_tokens) = req.max_tokens {
            payload["max_tokens"] = Value::from(max_tokens);
        }
        payload
    }

    /// Build an Anthropic Messages API (`/v1/messages`) JSON payload with deterministic tool
    /// ordering, tool_use/tool_result block conversion, and optional extended thinking.
    pub fn build_anthropic_payload(&self, req: &CompletionRequest, stream: bool) -> Value {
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
                    if msg.images.is_empty() {
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": msg.content,
                        }));
                    } else {
                        let mut blocks = Vec::with_capacity(msg.images.len() + 1);
                        for img in &msg.images {
                            blocks.push(serde_json::json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": img.media_type,
                                    "data": img.data_base64,
                                }
                            }));
                        }
                        if !msg.content.is_empty() {
                            blocks.push(serde_json::json!({
                                "type": "text",
                                "text": msg.content,
                            }));
                        }
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": blocks,
                        }));
                    }
                }
                ModelRole::Assistant => {
                    if msg.tool_calls.is_empty() {
                        messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": msg.content,
                        }));
                    } else {
                        let mut blocks = Vec::new();
                        if !msg.content.is_empty() {
                            blocks.push(serde_json::json!({
                                "type": "text",
                                "text": msg.content,
                            }));
                        }
                        for tc in &msg.tool_calls {
                            let input_val: Value =
                                serde_json::from_str(&repair_tool_arguments_json(
                                    &tc.arguments_json,
                                ))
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
                        messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": blocks,
                        }));
                    }
                }
                ModelRole::Tool => {
                    let tool_result_block = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id.clone().unwrap_or_default(),
                        "content": msg.content,
                    });
                    // Anthropic requires consecutive tool_result blocks to be grouped in a single
                    // `user` message.
                    let merged = if let Some(last) = messages.last_mut() {
                        if last["role"] == "user" {
                            if let Some(arr) = last["content"].as_array_mut() {
                                if arr
                                    .first()
                                    .and_then(|b| b["type"].as_str())
                                    == Some("tool_result")
                                {
                                    arr.push(tool_result_block.clone());
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        }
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

        let tools: Vec<Value> = req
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
            req.max_tokens
                .unwrap_or(budget + 8192)
                .max(budget + 1024)
        } else {
            req.max_tokens.unwrap_or(8192)
        };

        let mut payload = serde_json::json!({
            "model": self.effective_model(req),
            "max_tokens": max_tokens,
            "messages": messages,
            "stream": stream,
        });

        if !system_parts.is_empty() {
            payload["system"] = Value::String(system_parts.join("\n\n"));
        }
        if !tools.is_empty() {
            payload["tools"] = Value::Array(tools);
        }
        if let Some(budget) = thinking_budget {
            payload["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget,
            });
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
        };
        self.complete(&completion).await
    }

    /// Query the provider's `/models` endpoint to dynamically discover available models.
    pub async fn fetch_models(&self) -> Result<Vec<String>, LlmError> {
        let url = self.models_endpoint_url();
        let req = self
            .apply_auth_headers(self.http.get(&url))
            .timeout(Duration::from_secs(15));
        let resp = req.send().await?;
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

        let mut out = Vec::new();
        let mut seen = HashSet::new();

        if let Some(arr) = parsed["data"].as_array() {
            for item in arr {
                if let Some(id) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if seen.insert(id.to_string()) {
                        out.push(id.to_string());
                    }
                }
            }
        } else if let Some(arr) = parsed["models"].as_array() {
            for item in arr {
                let candidate = item["id"]
                    .as_str()
                    .or_else(|| item["name"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(id) = candidate {
                    if seen.insert(id.to_string()) {
                        out.push(id.to_string());
                    }
                }
            }
        } else if let Some(arr) = parsed.as_array() {
            for item in arr {
                let candidate = item
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(id) = candidate {
                    if seen.insert(id.to_string()) {
                        out.push(id.to_string());
                    }
                }
            }
        } else {
            return Err(LlmError::Malformed(
                "response JSON did not contain a `data` or `models` array".into(),
            ));
        }

        Ok(out)
    }

    /// Execute a streaming request across either OpenAI-compatible or Anthropic Messages protocol,
    /// invoking `on_delta` for each reasoning/content chunk and returning the assembled response.
    pub async fn complete_streaming<F>(
        &self,
        req: &CompletionRequest,
        on_delta: F,
    ) -> Result<InferenceResponse, LlmError>
    where
        F: FnMut(StreamDelta) + Send,
    {
        match self.config.protocol {
            ProviderProtocol::OpenAiCompatible => self.complete_streaming_openai(req, on_delta).await,
            ProviderProtocol::Anthropic => self.complete_streaming_anthropic(req, on_delta).await,
        }
    }

    async fn complete_streaming_openai<F>(
        &self,
        req: &CompletionRequest,
        mut on_delta: F,
    ) -> Result<InferenceResponse, LlmError>
    where
        F: FnMut(StreamDelta) + Send,
    {
        let url = self.openai_chat_completions_url();
        let payload = self.build_payload(req, true);

        let resp = self
            .apply_auth_headers(self.http.post(&url))
            .json(&payload)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await?;
            return Err(LlmError::Api {
                status: status.as_u16(),
                body,
            });
        }

        let mut acc = SseAccumulator::new(self.effective_model(req));
        let mut buffer = String::new();
        let mut byte_stream = resp.bytes_stream();

        while let Some(chunk) = byte_stream.next().await {
            let bytes = chunk?;
            buffer.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = buffer.find('\n') {
                let line = buffer[..pos].trim().to_string();
                buffer.drain(..=pos);
                for delta in acc.feed_sse_line(&line)? {
                    on_delta(delta);
                }
            }
        }
        if !buffer.trim().is_empty() {
            for delta in acc.feed_sse_line(buffer.trim())? {
                on_delta(delta);
            }
        }

        Ok(acc.finish())
    }

    async fn complete_streaming_anthropic<F>(
        &self,
        req: &CompletionRequest,
        mut on_delta: F,
    ) -> Result<InferenceResponse, LlmError>
    where
        F: FnMut(StreamDelta) + Send,
    {
        let url = self.anthropic_messages_url();
        let payload = self.build_anthropic_payload(req, true);

        let resp = self
            .apply_auth_headers(self.http.post(&url))
            .json(&payload)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await?;
            return Err(LlmError::Api {
                status: status.as_u16(),
                body,
            });
        }

        let mut acc = AnthropicSseAccumulator::new(self.effective_model(req));
        let mut buffer = String::new();
        let mut byte_stream = resp.bytes_stream();

        while let Some(chunk) = byte_stream.next().await {
            let bytes = chunk?;
            buffer.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = buffer.find('\n') {
                let line = buffer[..pos].trim().to_string();
                buffer.drain(..=pos);
                for delta in acc.feed_sse_line(&line)? {
                    on_delta(delta);
                }
            }
        }
        if !buffer.trim().is_empty() {
            for delta in acc.feed_sse_line(buffer.trim())? {
                on_delta(delta);
            }
        }

        Ok(acc.finish())
    }

    async fn complete_openai(&self, req: &CompletionRequest) -> Result<InferenceResponse, LlmError> {
        let url = self.openai_chat_completions_url();
        let payload = self.build_payload(req, false);

        let resp = self
            .apply_auth_headers(self.http.post(&url))
            .json(&payload)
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

        let prompt_cache_hit_tokens = parsed["usage"]["prompt_cache_hit_tokens"]
            .as_u64()
            .or_else(|| parsed["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64())
            .map(|n| n as u32);

        Ok(InferenceResponse {
            model: parsed["model"]
                .as_str()
                .unwrap_or_else(|| self.effective_model(req))
                .to_string(),
            content,
            reasoning_content,
            tool_calls,
            prompt_cache_hit_tokens,
        })
    }

    async fn complete_anthropic(
        &self,
        req: &CompletionRequest,
    ) -> Result<InferenceResponse, LlmError> {
        let url = self.anthropic_messages_url();
        let payload = self.build_anthropic_payload(req, false);

        let resp = self
            .apply_auth_headers(self.http.post(&url))
            .json(&payload)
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

        let mut content = String::new();
        let mut reasoning = String::new();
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

        Ok(InferenceResponse {
            model: parsed["model"]
                .as_str()
                .unwrap_or_else(|| self.effective_model(req))
                .to_string(),
            content,
            reasoning_content: if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            tool_calls,
            prompt_cache_hit_tokens,
        })
    }
}

#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Pure, IO-free SSE line accumulator for DeepSeek / OpenAI-compatible streams.
#[derive(Debug)]
pub struct SseAccumulator {
    model: String,
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    prompt_cache_hit_tokens: Option<u32>,
}

impl SseAccumulator {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            content: String::new(),
            reasoning: String::new(),
            tool_calls: BTreeMap::new(),
            prompt_cache_hit_tokens: None,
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
        let cache_hit = chunk["usage"]["prompt_cache_hit_tokens"]
            .as_u64()
            .or_else(|| chunk["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64());
        if let Some(hit) = cache_hit {
            let hit_u32 = hit as u32;
            self.prompt_cache_hit_tokens = Some(hit_u32);
            deltas.push(StreamDelta::CacheHitTokens(hit_u32));
        }

        if let Some(delta) = chunk["choices"].get(0).and_then(|c| c.get("delta")) {
            let reasoning_piece = delta["reasoning_content"]
                .as_str()
                .or_else(|| delta["reasoning"].as_str());
            if let Some(r) = reasoning_piece {
                if !r.is_empty() {
                    self.reasoning.push_str(r);
                    deltas.push(StreamDelta::Reasoning(r.to_string()));
                }
            }
            if let Some(c) = delta["content"].as_str() {
                if !c.is_empty() {
                    self.content.push_str(c);
                    deltas.push(StreamDelta::Content(c.to_string()));
                }
            }
            if let Some(tcs) = delta["tool_calls"].as_array() {
                for tc in tcs {
                    let idx = tc["index"].as_u64().unwrap_or(0) as usize;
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

        Ok(deltas)
    }

    pub fn finish(self) -> InferenceResponse {
        let tool_calls = self
            .tool_calls
            .into_values()
            .filter(|tc| !tc.name.is_empty())
            .map(|tc| ToolCall {
                id: if tc.id.is_empty() {
                    format!("call_{}", tc.name)
                } else {
                    tc.id
                },
                name: tc.name,
                arguments_json: repair_tool_arguments_json(&tc.arguments),
            })
            .collect();

        InferenceResponse {
            model: self.model,
            content: self.content,
            reasoning_content: if self.reasoning.is_empty() {
                None
            } else {
                Some(self.reasoning)
            },
            tool_calls,
            prompt_cache_hit_tokens: self.prompt_cache_hit_tokens,
        }
    }
}

/// Pure, IO-free SSE accumulator for Anthropic Messages API streams.
#[derive(Debug)]
pub struct AnthropicSseAccumulator {
    model: String,
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    prompt_cache_hit_tokens: Option<u32>,
}

impl AnthropicSseAccumulator {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            content: String::new(),
            reasoning: String::new(),
            tool_calls: BTreeMap::new(),
            prompt_cache_hit_tokens: None,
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
                        if let Some(obj) = block["input"].as_object() {
                            if !obj.is_empty() {
                                if let Ok(s) = serde_json::to_string(obj) {
                                    entry.arguments = s;
                                }
                            }
                        }
                    }
                    Some("text") => {
                        if let Some(t) = block["text"].as_str() {
                            if !t.is_empty() {
                                self.content.push_str(t);
                                deltas.push(StreamDelta::Content(t.to_string()));
                            }
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = block["thinking"].as_str() {
                            if !t.is_empty() {
                                self.reasoning.push_str(t);
                                deltas.push(StreamDelta::Reasoning(t.to_string()));
                            }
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
                        if let Some(t) = delta["text"].as_str() {
                            if !t.is_empty() {
                                self.content.push_str(t);
                                deltas.push(StreamDelta::Content(t.to_string()));
                            }
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = delta["thinking"].as_str() {
                            if !t.is_empty() {
                                self.reasoning.push_str(t);
                                deltas.push(StreamDelta::Reasoning(t.to_string()));
                            }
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
        let tool_calls = self
            .tool_calls
            .into_values()
            .filter(|tc| !tc.name.is_empty())
            .map(|tc| ToolCall {
                id: if tc.id.is_empty() {
                    format!("toolu_{}", tc.name)
                } else {
                    tc.id
                },
                name: tc.name,
                arguments_json: repair_tool_arguments_json(&tc.arguments),
            })
            .collect();

        InferenceResponse {
            model: self.model,
            content: self.content,
            reasoning_content: if self.reasoning.is_empty() {
                None
            } else {
                Some(self.reasoning)
            },
            tool_calls,
            prompt_cache_hit_tokens: self.prompt_cache_hit_tokens,
        }
    }
}

/// Repairs common malformed JSON tool-call outputs emitted by local/quantized servers
/// (e.g., Markdown ```json fences or trailing commas).
pub fn repair_tool_arguments_json(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "{}".into();
    }
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim().strip_suffix("```").unwrap_or(s).trim())
        .unwrap_or(trimmed);

    if serde_json::from_str::<Value>(unfenced).is_ok() {
        return unfenced.to_string();
    }

    let cleaned = unfenced.replace(",}", "}").replace(",]", "]");
    if serde_json::from_str::<Value>(&cleaned).is_ok() {
        return cleaned;
    }

    unfenced.to_string()
}

#[async_trait]
impl ModelProvider for DeepSeekProvider {
    async fn complete(&self, req: &CompletionRequest) -> Result<InferenceResponse, LlmError> {
        match self.config.protocol {
            ProviderProtocol::OpenAiCompatible => self.complete_openai(req).await,
            ProviderProtocol::Anthropic => self.complete_anthropic(req).await,
        }
    }

    async fn complete_stream(
        &self,
        req: &CompletionRequest,
        on_delta: &(dyn Fn(StreamDelta) + Send + Sync),
    ) -> Result<InferenceResponse, LlmError> {
        self.complete_streaming(req, |delta| on_delta(delta)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn deterministic_tool_schema_order_preserves_prefix_cache() {
        let provider = DeepSeekProvider::new(DeepSeekConfig::deepseek_api("test-key"));
        let mut tools = BTreeMap::new();
        tools.insert(
            "z_tool".into(),
            ToolSchema {
                name: "z_tool".into(),
                description: "last".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        );
        tools.insert(
            "a_tool".into(),
            ToolSchema {
                name: "a_tool".into(),
                description: "first".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        );

        let payload = provider.build_payload(
            &CompletionRequest {
                model: "deepseek-reasoner".into(),
                system_prompt: "You are Dive.".into(),
                messages: vec![],
                tools,
                enable_reasoning: true,
                reasoning_effort: ReasoningEffort::High,
                max_tokens: None,
            },
            false,
        );

        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["a_tool", "z_tool"]);
    }

    #[test]
    fn repairs_fenced_and_trailing_comma_tool_json() {
        let fenced = "```json\n{\"path\":\"src/lib.rs\",}\n```";
        let repaired = repair_tool_arguments_json(fenced);
        let parsed: Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["path"], "src/lib.rs");
    }

    #[test]
    fn sse_accumulator_parses_reasoning_content_tool_calls_and_cache_hits() {
        let mut acc = SseAccumulator::new("deepseek-reasoner");
        let lines = [
            r#"data: {"model":"deepseek-reasoner","choices":[{"delta":{"reasoning_content":"Inspecting "}}]}"#,
            r#"data: {"choices":[{"delta":{"reasoning":"worktree."}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"tc_99","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Cargo.toml\",}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"Checking Cargo.toml."}}],"usage":{"prompt_cache_hit_tokens":1024}}"#,
            "data: [DONE]",
        ];

        let mut seen = Vec::new();
        for line in lines {
            seen.extend(acc.feed_sse_line(line).unwrap());
        }

        assert!(seen.contains(&StreamDelta::Reasoning("Inspecting ".into())));
        assert!(seen.contains(&StreamDelta::Reasoning("worktree.".into())));
        assert!(seen.contains(&StreamDelta::Content("Checking Cargo.toml.".into())));
        assert!(seen.contains(&StreamDelta::CacheHitTokens(1024)));

        let finished = acc.finish();
        assert_eq!(
            finished.reasoning_content.as_deref(),
            Some("Inspecting worktree.")
        );
        assert_eq!(finished.content, "Checking Cargo.toml.");
        assert_eq!(finished.prompt_cache_hit_tokens, Some(1024));
        assert_eq!(finished.tool_calls.len(), 1);
        assert_eq!(finished.tool_calls[0].id, "tc_99");
        assert_eq!(finished.tool_calls[0].name, "read_file");
        assert_eq!(
            serde_json::from_str::<Value>(&finished.tool_calls[0].arguments_json).unwrap()["path"],
            "Cargo.toml"
        );
    }

    #[test]
    fn builds_anthropic_payload_with_coalesced_tool_results_and_thinking() {
        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            "https://api.anthropic.com/v1",
            "sk-ant-test",
            "claude-sonnet-4-5",
        ));
        let mut tools = BTreeMap::new();
        tools.insert(
            "read_file".into(),
            ToolSchema {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        );
        let payload = provider.build_anthropic_payload(
            &CompletionRequest {
                model: "claude-sonnet-4-5".into(),
                system_prompt: "You are Dive.".into(),
                messages: vec![
                    InferenceMessage {
                        role: ModelRole::User,
                        content: "Inspect files".into(),
                        images: vec![],
                        reasoning_content: None,
                        tool_call_id: None,
                        tool_calls: vec![],
                    },
                    InferenceMessage {
                        role: ModelRole::Assistant,
                        content: String::new(),
                        images: vec![],
                        reasoning_content: None,
                        tool_call_id: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "toolu_1".into(),
                                name: "read_file".into(),
                                arguments_json: r#"{"path":"Cargo.toml"}"#.into(),
                            },
                            ToolCall {
                                id: "toolu_2".into(),
                                name: "read_file".into(),
                                arguments_json: r#"{"path":"README.md"}"#.into(),
                            },
                        ],
                    },
                    InferenceMessage {
                        role: ModelRole::Tool,
                        content: "cargo contents".into(),
                        images: vec![],
                        reasoning_content: None,
                        tool_call_id: Some("toolu_1".into()),
                        tool_calls: vec![],
                    },
                    InferenceMessage {
                        role: ModelRole::Tool,
                        content: "readme contents".into(),
                        images: vec![],
                        reasoning_content: None,
                        tool_call_id: Some("toolu_2".into()),
                        tool_calls: vec![],
                    },
                ],
                tools,
                enable_reasoning: true,
                reasoning_effort: ReasoningEffort::Medium,
                max_tokens: None,
            },
            true,
        );

        assert_eq!(payload["system"], "You are Dive.");
        assert_eq!(payload["thinking"]["type"], "enabled");
        assert_eq!(payload["thinking"]["budget_tokens"], 4096);
        assert!(payload["max_tokens"].as_u64().unwrap() > 4096);
        assert_eq!(payload["tools"][0]["name"], "read_file");
        assert_eq!(payload["tools"][0]["input_schema"]["type"], "object");

        // Consecutive tool results must be coalesced into a single user message.
        let msgs = payload["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][1]["tool_use_id"], "toolu_2");
    }

    #[test]
    fn anthropic_sse_accumulator_parses_thinking_text_and_tool_use() {
        let mut acc = AnthropicSseAccumulator::new("claude-sonnet-4-5");
        let lines = [
            "event: message_start",
            r#"data: {"type":"message_start","message":{"model":"claude-sonnet-4-5","usage":{"cache_read_input_tokens":512}}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Planning tool call."}}"#,
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Reading file now."}}"#,
            r#"data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_abc","name":"read_file","input":{}}}"#,
            r#"data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"README.md\"}"}}"#,
            r#"data: {"type":"message_stop"}"#,
        ];

        let mut seen = Vec::new();
        for line in lines {
            seen.extend(acc.feed_sse_line(line).unwrap());
        }

        assert!(seen.contains(&StreamDelta::CacheHitTokens(512)));
        assert!(seen.contains(&StreamDelta::Reasoning("Planning tool call.".into())));
        assert!(seen.contains(&StreamDelta::Content("Reading file now.".into())));

        let finished = acc.finish();
        assert_eq!(finished.model, "claude-sonnet-4-5");
        assert_eq!(
            finished.reasoning_content.as_deref(),
            Some("Planning tool call.")
        );
        assert_eq!(finished.content, "Reading file now.");
        assert_eq!(finished.prompt_cache_hit_tokens, Some(512));
        assert_eq!(finished.tool_calls.len(), 1);
        assert_eq!(finished.tool_calls[0].id, "toolu_abc");
        assert_eq!(finished.tool_calls[0].name, "read_file");
        assert_eq!(
            serde_json::from_str::<Value>(&finished.tool_calls[0].arguments_json).unwrap()["path"],
            "README.md"
        );
    }

    #[tokio::test]
    async fn fetches_models_and_completes_over_anthropic_protocol() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let body = if req_text.starts_with("GET /v1/models") {
                    assert!(req_text.to_ascii_lowercase().contains("x-api-key: sk-ant-mock"));
                    assert!(req_text.to_ascii_lowercase().contains("anthropic-version: 2023-06-01"));
                    serde_json::json!({
                        "data": [
                            {"id": "claude-sonnet-4-5"},
                            {"id": "claude-opus-4-1"}
                        ]
                    })
                    .to_string()
                } else {
                    assert!(req_text.starts_with("POST /v1/messages"));
                    serde_json::json!({
                        "model": "claude-sonnet-4-5",
                        "content": [
                            {"type": "thinking", "thinking": "Checked prompt."},
                            {"type": "text", "text": "Hello from Claude!"}
                        ],
                        "usage": {"cache_read_input_tokens": 256}
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            format!("http://{addr}/v1"),
            "sk-ant-mock",
            "claude-sonnet-4-5",
        ));

        let models = provider.fetch_models().await.unwrap();
        assert_eq!(models, vec!["claude-sonnet-4-5", "claude-opus-4-1"]);

        let resp = provider
            .complete(&CompletionRequest {
                model: "claude-sonnet-4-5".into(),
                system_prompt: "Be concise.".into(),
                messages: vec![InferenceMessage {
                    role: ModelRole::User,
                    content: "Hi".into(),
                    images: vec![],
                    reasoning_content: None,
                    tool_call_id: None,
                    tool_calls: vec![],
                }],
                tools: BTreeMap::new(),
                enable_reasoning: true,
                reasoning_effort: ReasoningEffort::Low,
                max_tokens: None,
            })
            .await
            .unwrap();
        assert_eq!(resp.content, "Hello from Claude!");
        assert_eq!(resp.reasoning_content.as_deref(), Some("Checked prompt."));
        assert_eq!(resp.prompt_cache_hit_tokens, Some(256));
    }

    #[test]
    fn serializes_multimodal_images_for_openai_and_anthropic_protocols() {
        use dive_proto::ImageAttachment;

        let img = ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
            filename: Some("shot.png".into()),
        };
        let req = CompletionRequest {
            model: "vision-model".into(),
            system_prompt: String::new(),
            messages: vec![InferenceMessage {
                role: ModelRole::User,
                content: "Describe this screenshot".into(),
                images: vec![img],
                reasoning_content: None,
                tool_call_id: None,
                tool_calls: vec![],
            }],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            max_tokens: None,
        };

        let openai = DeepSeekProvider::new(DeepSeekConfig::deepseek_api("k"));
        let oa_payload = openai.build_payload(&req, false);
        let oa_content = oa_payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(oa_content.len(), 2);
        assert_eq!(oa_content[0]["type"], "text");
        assert_eq!(oa_content[0]["text"], "Describe this screenshot");
        assert_eq!(oa_content[1]["type"], "image_url");
        assert_eq!(
            oa_content[1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );

        let anthropic = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            "https://api.anthropic.com/v1",
            "k",
            "claude-sonnet-4-5",
        ));
        let an_payload = anthropic.build_anthropic_payload(&req, false);
        let an_content = an_payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(an_content.len(), 2);
        assert_eq!(an_content[0]["type"], "image");
        assert_eq!(an_content[0]["source"]["type"], "base64");
        assert_eq!(an_content[0]["source"]["media_type"], "image/png");
        assert_eq!(an_content[0]["source"]["data"], "iVBORw0KGgo=");
        assert_eq!(an_content[1]["type"], "text");
        assert_eq!(an_content[1]["text"], "Describe this screenshot");
    }
}

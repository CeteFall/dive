use async_trait::async_trait;
use dive_proto::{
    InferenceMessage, InferenceRequest, InferenceResponse, ModelRole, ReasoningEffort, ToolCall,
};
use futures_lite::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use thiserror::Error;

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

/// Incremental deltas emitted while streaming a DeepSeek response.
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
    pub base_url: String,
    pub api_key: String,
    pub default_model: String,
}

impl DeepSeekConfig {
    pub fn deepseek_api(api_key: impl Into<String>) -> Self {
        Self {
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
            base_url: base_url.into(),
            api_key: api_key.into(),
            default_model: default_model.into(),
        }
    }
}

/// DeepSeek-native OpenAI-compatible provider with:
/// 1. Stable prefix & deterministic tool ordering for maximum prompt cache hits.
/// 2. Multi-turn reasoning hygiene (never re-sends stale `reasoning_content`).
/// 3. Tolerant tool-call JSON repair for open-weight self-hosted servers (vLLM/SGLang/Ollama).
/// 4. Native SSE streaming support for `reasoning_content`, `content`, and streamed `tool_calls`.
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

    /// Build a prefix-cache-stable OpenAI-compatible JSON payload.
    pub fn build_payload(&self, req: &CompletionRequest, stream: bool) -> Value {
        let mut messages = Vec::with_capacity(req.messages.len() + 1);
        if !req.system_prompt.is_empty() {
            messages.push(serde_json::json!({
                "role": "system",
                "content": req.system_prompt,
            }));
        }

        // DeepSeek best practice: only send clean role/content/tool_call_id; omit prior reasoning.
        for msg in &req.messages {
            let role = match msg.role {
                ModelRole::System => "system",
                ModelRole::User => "user",
                ModelRole::Assistant => "assistant",
                ModelRole::Tool => "tool",
            };
            let mut obj = serde_json::json!({
                "role": role,
                "content": msg.content,
            });
            if let Some(rc) = &msg.reasoning_content {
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
            "model": if req.model.is_empty() { &self.config.default_model } else { &req.model },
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

    /// Execute a streaming DeepSeek request, invoking `on_delta` for each reasoning/content chunk
    /// and returning the assembled `InferenceResponse` (with repaired tool calls).
    pub async fn complete_streaming<F>(
        &self,
        req: &CompletionRequest,
        mut on_delta: F,
    ) -> Result<InferenceResponse, LlmError>
    where
        F: FnMut(StreamDelta) + Send,
    {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let payload = self.build_payload(req, true);

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.config.api_key)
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

        let mut acc = SseAccumulator::new(if req.model.is_empty() {
            self.config.default_model.clone()
        } else {
            req.model.clone()
        });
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
        if let Some(hit) = chunk["usage"]["prompt_cache_hit_tokens"].as_u64() {
            let hit_u32 = hit as u32;
            self.prompt_cache_hit_tokens = Some(hit_u32);
            deltas.push(StreamDelta::CacheHitTokens(hit_u32));
        }

        if let Some(delta) = chunk["choices"].get(0).and_then(|c| c.get("delta")) {
            if let Some(r) = delta["reasoning_content"].as_str() {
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

/// Repairs common malformed JSON tool-call outputs emitted by local/quantized DeepSeek servers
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
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let payload = self.build_payload(req, false);

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.config.api_key)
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
        let reasoning_content = message["reasoning_content"].as_str().map(ToOwned::to_owned);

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
            .map(|n| n as u32);

        Ok(InferenceResponse {
            model: parsed["model"]
                .as_str()
                .unwrap_or(&req.model)
                .to_string(),
            content,
            reasoning_content,
            tool_calls,
            prompt_cache_hit_tokens,
        })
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
            r#"data: {"choices":[{"delta":{"reasoning_content":"worktree."}}]}"#,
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
}

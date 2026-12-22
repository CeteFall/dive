mod provider;
mod repair;
mod sse;

pub use provider::{DeepSeekConfig, DeepSeekProvider, DiscoveredModel, ProviderConfig};
pub use repair::repair_tool_arguments_json;
pub use sse::{AnthropicSseAccumulator, ResponsesSseAccumulator, SseAccumulator};

use async_trait::async_trait;
use dive_proto::{InferenceMessage, InferenceResponse, ReasoningEffort, TokenUsage, ToolCall};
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
    /// Optional stable routing/cache key (e.g. thread ID) passed as `prompt_cache_key` on
    /// OpenAI Responses API requests so KV cache stays sticky to the same upstream replica.
    pub prompt_cache_key: Option<String>,
}

/// Incremental deltas emitted while streaming a model response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDelta {
    Reasoning(String),
    Content(String),
    CacheHitTokens(u32),
    Usage(TokenUsage),
    /// Emitted as soon as a tool call's name and JSON arguments are finalized in the stream
    /// (before `[DONE]` / `message_stop`), allowing read-only tools to begin executing while
    /// subsequent tool calls are still streaming.
    ToolCallReady(ToolCall),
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
        if let Some(ref r) = resp.reasoning_content
            && !r.is_empty()
        {
            on_delta(StreamDelta::Reasoning(r.clone()));
        }
        if !resp.content.is_empty() {
            on_delta(StreamDelta::Content(resp.content.clone()));
        }
        Ok(resp)
    }

    async fn web_search(&self, _query: &str, _count: usize) -> Result<String, LlmError> {
        Err(LlmError::Malformed(
            "web_search is not supported by this provider".into(),
        ))
    }

    async fn web_fetch(&self, _url: &str) -> Result<String, LlmError> {
        Err(LlmError::Malformed(
            "web_fetch is not supported by this provider".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::{ImageAttachment, ModelRole, ProviderProtocol, ToolCall};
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
            prompt_cache_key: None,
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
                    InferenceMessage::text(ModelRole::User, "Inspect files"),
                    InferenceMessage {
                        role: ModelRole::Assistant,
                        content: String::new(),
                        images: vec![],
                        files: vec![],
                        reasoning_content: None,
                        reasoning_signature: None,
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
                        is_error: false,
                    },
                    InferenceMessage::tool_result("toolu_1", "cargo contents", false),
                    InferenceMessage::tool_result("toolu_2", "file not found", true),
                ],
                tools,
                enable_reasoning: true,
                reasoning_effort: ReasoningEffort::Medium,
                max_tokens: None,
            prompt_cache_key: None,
            },
            true,
        );

        assert_eq!(payload["system"][0]["type"], "text");
        assert_eq!(payload["system"][0]["text"], "You are Dive.");
        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(payload["thinking"]["type"], "enabled");
        assert_eq!(payload["thinking"]["budget_tokens"], 4096);
        assert!(payload["max_tokens"].as_u64().unwrap() > 4096);
        assert_eq!(payload["tools"][0]["name"], "read_file");
        assert_eq!(payload["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(payload["tools"][0]["cache_control"]["type"], "ephemeral");

        let msgs = payload["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert!(msgs[2]["content"][0].get("is_error").is_none());
        assert_eq!(msgs[2]["content"][1]["tool_use_id"], "toolu_2");
        assert_eq!(msgs[2]["content"][1]["is_error"], true);
        assert_eq!(msgs[2]["content"][1]["cache_control"]["type"], "ephemeral");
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
                    assert!(
                        req_text
                            .to_ascii_lowercase()
                            .contains("x-api-key: sk-ant-mock")
                    );
                    assert!(
                        req_text
                            .to_ascii_lowercase()
                            .contains("anthropic-version: 2023-06-01")
                    );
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
                messages: vec![InferenceMessage::text(ModelRole::User, "Hi")],
                tools: BTreeMap::new(),
                enable_reasoning: true,
                reasoning_effort: ReasoningEffort::Low,
                max_tokens: None,
            prompt_cache_key: None,
            })
            .await
            .unwrap();
        assert_eq!(resp.content, "Hello from Claude!");
        assert_eq!(resp.reasoning_content.as_deref(), Some("Checked prompt."));
        assert_eq!(resp.prompt_cache_hit_tokens, Some(256));
    }

    #[test]
    fn serializes_multimodal_images_for_openai_and_anthropic_protocols() {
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
                files: vec![],
                reasoning_content: None,
                reasoning_signature: None,
                tool_call_id: None,
                tool_calls: vec![],
                is_error: false,
            }],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            max_tokens: None,
            prompt_cache_key: None,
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

    #[test]
    fn coalesces_adjacent_anthropic_user_messages_and_marks_openai_tool_errors() {
        let req = CompletionRequest {
            model: "test-model".into(),
            system_prompt: String::new(),
            messages: vec![
                InferenceMessage::text(ModelRole::User, "first"),
                InferenceMessage::text(ModelRole::User, "second"),
                InferenceMessage::tool_result("call_1", "exit 1: compile failed", true),
            ],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            max_tokens: None,
            prompt_cache_key: None,
        };

        let openai = DeepSeekProvider::new(DeepSeekConfig::deepseek_api("k"));
        let oa = openai.build_payload(&req, false);
        assert_eq!(
            oa["messages"][2]["content"],
            "[tool_error]\nexit 1: compile failed"
        );

        let anthropic = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            "https://api.anthropic.com/v1",
            "k",
            "claude-sonnet-4-5",
        ));
        let an = anthropic.build_anthropic_payload(&req, false);
        assert_eq!(an["messages"].as_array().unwrap().len(), 2);
        let first_blocks = an["messages"][0]["content"].as_array().unwrap();
        assert_eq!(first_blocks.len(), 2);
        assert_eq!(first_blocks[0]["text"], "first");
        assert_eq!(first_blocks[1]["text"], "second");
        assert_eq!(an["messages"][1]["content"][0]["is_error"], true);
    }

    #[tokio::test]
    async fn web_search_and_fetch_use_deepseek_tools_api_and_fallback_to_server_tool() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");

                let (status, body) = if first_line.starts_with("POST /v1/tools/search") {
                    if req_str.contains("fallback-trigger") {
                        ("404 Not Found", r#"{"error":"not found"}"#.to_string())
                    } else {
                        (
                            "200 OK",
                            serde_json::json!({
                                "results": [{
                                    "title": "DeepSeek Harness",
                                    "url": "https://github.com/deepseek-ai/deepseek-harness",
                                    "summary": "Modular agent runtime with tool-web."
                                }]
                            })
                            .to_string(),
                        )
                    }
                } else if first_line.starts_with("POST /v1/tools/fetch") {
                    (
                        "200 OK",
                        serde_json::json!({
                            "title": "DeepSeek Docs",
                            "content": "# Docs\nTool web overview."
                        })
                        .to_string(),
                    )
                } else if first_line.starts_with("POST /v1/chat/completions") {
                    assert!(req_str.contains("deepseek_web_search"));
                    (
                        "200 OK",
                        serde_json::json!({
                            "model": "deepseek-reasoner",
                            "choices": [{
                                "message": {
                                    "content": "Found via server-side search: 7 tools."
                                }
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::OpenAiCompatible,
            format!("http://{addr}/v1"),
            "sk-test",
            "deepseek-reasoner",
        ));

        let search_out = provider.web_search("deepseek-harness", 5).await.unwrap();
        assert!(search_out.contains("DeepSeek Harness"));
        assert!(search_out.contains("https://github.com/deepseek-ai/deepseek-harness"));

        let fetch_out = provider
            .web_fetch("https://api-docs.deepseek.com/")
            .await
            .unwrap();
        assert!(fetch_out.contains("DeepSeek Docs"));
        assert!(fetch_out.contains("Tool web overview."));

        let fallback_out = provider.web_search("fallback-trigger", 5).await.unwrap();
        assert!(fallback_out.contains("Found via server-side search: 7 tools."));

        // Subsequent search skips `/tools/search` (cached unsupported) and hits `/chat/completions` directly.
        let cached_fallback_out = provider.web_search("cached-fallback", 5).await.unwrap();
        assert!(cached_fallback_out.contains("Found via server-side search: 7 tools."));
    }

    #[test]
    fn deepseek_messages_payload_passes_back_thinking_and_uses_effort_without_budget_choke() {
        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            "http://gateway.example.local:4000/v1",
            "sk-test",
            "deepseek-reasoner",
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
                model: "deepseek-reasoner".into(),
                system_prompt: "You are Dive.".into(),
                messages: vec![
                    InferenceMessage::text(ModelRole::User, "Check Cargo.toml"),
                    InferenceMessage {
                        role: ModelRole::Assistant,
                        content: "Reading Cargo.toml.".into(),
                        images: vec![],
                        files: vec![],
                        reasoning_content: Some("Need to inspect workspace dependencies.".into()),
                        reasoning_signature: None,
                        tool_call_id: None,
                        tool_calls: vec![ToolCall {
                            id: "toolu_ds_1".into(),
                            name: "read_file".into(),
                            arguments_json: r#"{"path":"Cargo.toml"}"#.into(),
                        }],
                        is_error: false,
                    },
                    InferenceMessage::tool_result("toolu_ds_1", "[workspace]", false),
                ],
                tools,
                enable_reasoning: true,
                reasoning_effort: ReasoningEffort::High,
                max_tokens: None,
            prompt_cache_key: None,
            },
            true,
        );

        assert_eq!(payload["system"], "You are Dive.");
        assert_eq!(
            payload["thinking"],
            serde_json::json!({ "type": "enabled" })
        );
        assert!(payload["thinking"].get("budget_tokens").is_none());
        assert_eq!(
            payload["output_config"],
            serde_json::json!({ "effort": "high" })
        );
        assert_eq!(payload["max_tokens"], 65_536);
        assert!(payload["tools"][0].get("cache_control").is_none());

        let assistant_blocks = payload["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 3);
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(
            assistant_blocks[0]["thinking"],
            "Need to inspect workspace dependencies."
        );
        assert_eq!(assistant_blocks[1]["type"], "text");
        assert_eq!(assistant_blocks[2]["type"], "tool_use");
    }

    #[test]
    fn anthropic_messages_url_supports_v1_anthropic_and_bare_host_bases() {
        let cases = [
            (
                "https://api.anthropic.com/v1",
                "https://api.anthropic.com/v1/messages",
            ),
            (
                "https://api.anthropic.com",
                "https://api.anthropic.com/v1/messages",
            ),
            (
                "https://api.deepseek.com/anthropic",
                "https://api.deepseek.com/anthropic/v1/messages",
            ),
            (
                "http://gateway.local:4000/v1",
                "http://gateway.local:4000/v1/messages",
            ),
            (
                "http://gateway.local:4000",
                "http://gateway.local:4000/v1/messages",
            ),
            (
                "https://proxy.example.com/v1/messages",
                "https://proxy.example.com/v1/messages",
            ),
        ];
        for (base, expected) in cases {
            let p = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
                ProviderProtocol::Anthropic,
                base,
                "k",
                "deepseek-reasoner",
            ));
            assert_eq!(p.anthropic_messages_url(), expected, "base={base}");
        }
    }

    #[test]
    fn anthropic_sse_captures_cache_and_usage_from_message_delta_and_openai_reasoning_tokens() {
        let mut acc = AnthropicSseAccumulator::new("deepseek-reasoner");
        let lines = [
            r#"data: {"type":"message_start","message":{"model":"deepseek-reasoner","usage":{"input_tokens":200,"output_tokens":0}}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"OK"}}"#,
            r#"data: {"type":"message_delta","usage":{"input_tokens":200,"cache_read_input_tokens":1792,"output_tokens":14}}"#,
            r#"data: {"type":"message_stop"}"#,
        ];
        for l in lines {
            acc.feed_sse_line(l).unwrap();
        }
        let resp = acc.finish();
        assert_eq!(resp.prompt_cache_hit_tokens, Some(1792));
        let usage = resp.usage.unwrap();
        assert_eq!(usage.cache_hit_tokens, 1792);
        assert_eq!(usage.prompt_tokens, 1992);
        assert_eq!(usage.completion_tokens, 14);

        let mut oa = SseAccumulator::new("deepseek-reasoner");
        oa.feed_sse_line(
            r#"data: {"choices":[{"delta":{"content":"OK"}}],"usage":{"prompt_tokens":2017,"completion_tokens":1,"completion_tokens_details":{"reasoning_tokens":9}}}"#,
        )
        .unwrap();
        let oa_resp = oa.finish();
        assert_eq!(oa_resp.usage.unwrap().completion_tokens, 9);
    }

    #[test]
    fn openai_sse_takes_max_standard_cache_field_and_preserves_usage_across_chunks() {
        let mut acc = SseAccumulator::new("gpt-4.1");
        // Chunk 1: gateway sets `prompt_cache_hit_tokens: 0` while populating standard `prompt_tokens_details.cached_tokens`.
        acc.feed_sse_line(
            r#"data: {"choices":[{"delta":{"content":"Hi"}}],"usage":{"prompt_tokens":10000,"completion_tokens":10,"prompt_cache_hit_tokens":0,"prompt_tokens_details":{"cached_tokens":8192}}}"#,
        )
        .unwrap();
        // Chunk 2: trailing usage chunk omits cached_tokens; accumulator must not clobber earlier hit count.
        acc.feed_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10000,"completion_tokens":42}}"#,
        )
        .unwrap();
        let resp = acc.finish();
        assert_eq!(resp.prompt_cache_hit_tokens, Some(8192));
        let usage = resp.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10000);
        assert_eq!(usage.completion_tokens, 42);
        assert_eq!(usage.cache_hit_tokens, 8192);
    }

    #[test]
    fn sse_accumulators_emit_tool_call_ready_before_stream_ends() {
        // 1. OpenAI SSE: emits index 0 ready as soon as index 1 starts streaming.
        let mut oa = SseAccumulator::new("deepseek-reasoner");
        let d1 = oa
            .feed_sse_line(
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
            )
            .unwrap();
        assert!(d1.is_empty());
        let d2 = oa
            .feed_sse_line(
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c1","function":{"name":"read_file","arguments":"{\"path\":\"b.rs\"}"}}]}}]}"#,
            )
            .unwrap();
        assert_eq!(d2.len(), 1);
        match &d2[0] {
            StreamDelta::ToolCallReady(tc) => {
                assert_eq!(tc.id, "c0");
                assert_eq!(tc.name, "read_file");
                assert_eq!(tc.arguments_json, r#"{"path":"a.rs"}"#);
            }
            other => panic!("expected ToolCallReady, got {other:?}"),
        }

        // 2. Anthropic SSE: emits ToolCallReady on content_block_stop.
        let mut ant = AnthropicSseAccumulator::new("claude-sonnet");
        ant.feed_sse_line(
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"search_text"}}"#,
        )
        .unwrap();
        ant.feed_sse_line(
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"main\"}"}}"#,
        )
        .unwrap();
        let stop = ant
            .feed_sse_line(r#"data: {"type":"content_block_stop","index":0}"#)
            .unwrap();
        assert_eq!(stop.len(), 1);
        match &stop[0] {
            StreamDelta::ToolCallReady(tc) => {
                assert_eq!(tc.id, "toolu_1");
                assert_eq!(tc.name, "search_text");
                assert_eq!(tc.arguments_json, r#"{"query":"main"}"#);
            }
            other => panic!("expected ToolCallReady, got {other:?}"),
        }
    }

    async fn spawn_mock_http_server<F>(handler: F) -> String
    where
        F: Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = std::sync::Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = sock.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && buf.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let end = header_end.unwrap_or(buf.len());
                    let header_str = String::from_utf8_lossy(&buf[..end]).into_owned();
                    let path = header_str
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body_str =
                        String::from_utf8_lossy(&buf[end..buf.len().min(end + content_len)])
                            .into_owned();
                    let (status, resp_body) = h(path, &header_str, &body_str);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    fn sample_file(filename: &str, media_type: &str, raw: &[u8]) -> dive_proto::FileAttachment {
        use base64::Engine as _;
        dive_proto::FileAttachment {
            filename: filename.into(),
            media_type: media_type.into(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(raw),
            size_bytes: raw.len() as u64,
            file_id: None,
        }
    }

    #[tokio::test]
    async fn openai_files_api_uploads_caches_and_sends_file_id() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        let uploads = Arc::new(AtomicUsize::new(0));
        let seen_payload = Arc::new(Mutex::new(None::<Value>));
        let uploads_c = uploads.clone();
        let seen_c = seen_payload.clone();

        let base = spawn_mock_http_server(move |path, _headers, body| match path {
            "/v1/files" => {
                uploads_c.fetch_add(1, Ordering::SeqCst);
                assert!(body.contains("name=\"purpose\"\r\n\r\nuser_data"));
                assert!(body.contains("filename=\"spec.pdf\""));
                (200, r#"{"id":"file_oa_123"}"#.into())
            }
            "/v1/chat/completions" => {
                *seen_c.lock().unwrap() = serde_json::from_str(body).ok();
                (
                    200,
                    r#"{"choices":[{"message":{"content":"Read spec.pdf"}}]}"#.into(),
                )
            }
            _ => (404, "{}".into()),
        })
        .await;

        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::OpenAiCompatible,
            base,
            "sk-test",
            "gpt-4.1",
        ));
        let req = CompletionRequest {
            model: "gpt-4.1".into(),
            system_prompt: String::new(),
            messages: vec![InferenceMessage {
                role: ModelRole::User,
                content: "Summarize".into(),
                images: vec![],
                files: vec![sample_file(
                    "spec.pdf",
                    "application/pdf",
                    b"%PDF-1.4\nhello",
                )],
                reasoning_content: None,
                reasoning_signature: None,
                tool_call_id: None,
                tool_calls: vec![],
                is_error: false,
            }],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            max_tokens: None,
            prompt_cache_key: None,
        };

        let r1 = provider.complete(&req).await.unwrap();
        assert_eq!(r1.content, "Read spec.pdf");
        let r2 = provider.complete(&req).await.unwrap();
        assert_eq!(r2.content, "Read spec.pdf");
        // Second turn reuses cached file_id without re-uploading.
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        let payload = seen_payload.lock().unwrap().clone().unwrap();
        let parts = payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "file");
        assert_eq!(parts[1]["file"]["file_id"], "file_oa_123");
    }

    #[tokio::test]
    async fn anthropic_files_api_sends_beta_header_and_document_file_id() {
        use std::sync::{Arc, Mutex};
        let seen_beta = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_payload = Arc::new(Mutex::new(None::<Value>));
        let beta_c = seen_beta.clone();
        let payload_c = seen_payload.clone();

        let base = spawn_mock_http_server(move |path, headers, body| {
            for line in headers.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("anthropic-beta")
                {
                    beta_c.lock().unwrap().push(format!("{path}:{}", v.trim()));
                }
            }
            match path {
                "/v1/files" => (200, r#"{"id":"file_ant_456"}"#.into()),
                "/v1/messages" => {
                    *payload_c.lock().unwrap() = serde_json::from_str(body).ok();
                    (
                        200,
                        r#"{"content":[{"type":"text","text":"Analyzed doc"}]}"#.into(),
                    )
                }
                _ => (404, "{}".into()),
            }
        })
        .await;

        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            base,
            "sk-ant-test",
            "claude-sonnet-4-5",
        ));
        let req = CompletionRequest {
            model: "claude-sonnet-4-5".into(),
            system_prompt: String::new(),
            messages: vec![InferenceMessage {
                role: ModelRole::User,
                content: "Review".into(),
                images: vec![],
                files: vec![sample_file("design.pdf", "application/pdf", b"%PDF-1.7")],
                reasoning_content: None,
                reasoning_signature: None,
                tool_call_id: None,
                tool_calls: vec![],
                is_error: false,
            }],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            max_tokens: None,
            prompt_cache_key: None,
        };

        let resp = provider.complete(&req).await.unwrap();
        assert_eq!(resp.content, "Analyzed doc");
        let betas = seen_beta.lock().unwrap().clone();
        assert!(betas.contains(&"/v1/files:files-api-2025-04-14".into()));
        assert!(betas.contains(&"/v1/messages:files-api-2025-04-14".into()));
        let payload = seen_payload.lock().unwrap().clone().unwrap();
        let blocks = payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "document");
        assert_eq!(blocks[0]["source"]["type"], "file");
        assert_eq!(blocks[0]["source"]["file_id"], "file_ant_456");
    }

    #[tokio::test]
    async fn files_api_falls_back_inline_on_404_and_chat_400() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        // Case A: provider returns 404 on /v1/files -> inlines UTF-8 text and skips upload on 2nd call.
        let file_hits = Arc::new(AtomicUsize::new(0));
        let seen_oa = Arc::new(Mutex::new(None::<Value>));
        let hits_c = file_hits.clone();
        let oa_c = seen_oa.clone();
        let base_404 = spawn_mock_http_server(move |path, _h, body| match path {
            "/v1/files" => {
                hits_c.fetch_add(1, Ordering::SeqCst);
                (404, r#"{"error":"not found"}"#.into())
            }
            "/v1/chat/completions" => {
                *oa_c.lock().unwrap() = serde_json::from_str(body).ok();
                (200, r#"{"choices":[{"message":{"content":"ok"}}]}"#.into())
            }
            _ => (404, "{}".into()),
        })
        .await;

        let p_404 = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::OpenAiCompatible,
            base_404,
            "sk-test",
            "deepseek-chat",
        ));
        let req_txt = CompletionRequest {
            model: "deepseek-chat".into(),
            system_prompt: String::new(),
            messages: vec![InferenceMessage {
                role: ModelRole::User,
                content: "Check code".into(),
                images: vec![],
                files: vec![sample_file("main.rs", "text/plain", b"fn main() {}")],
                reasoning_content: None,
                reasoning_signature: None,
                tool_call_id: None,
                tool_calls: vec![],
                is_error: false,
            }],
            tools: BTreeMap::new(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Off,
            max_tokens: None,
            prompt_cache_key: None,
        };
        p_404.complete(&req_txt).await.unwrap();
        p_404.complete(&req_txt).await.unwrap();
        assert_eq!(file_hits.load(Ordering::SeqCst), 1);
        let payload = seen_oa.lock().unwrap().clone().unwrap();
        let parts = payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "text");
        assert!(parts[1]["text"].as_str().unwrap().contains("fn main() {}"));

        // Case B: provider accepts /v1/files but rejects file_id in /v1/chat/completions with 400 -> retries inline once.
        let chat_attempts = Arc::new(AtomicUsize::new(0));
        let attempts_c = chat_attempts.clone();
        let base_400 = spawn_mock_http_server(move |path, _h, body| match path {
            "/v1/files" => (200, r#"{"id":"file_bad_ref"}"#.into()),
            "/v1/chat/completions" => {
                let n = attempts_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert!(body.contains("file_bad_ref"));
                    (400, r#"{"error":"unsupported file_id"}"#.into())
                } else {
                    assert!(body.contains("fn main() {}"));
                    (
                        200,
                        r#"{"choices":[{"message":{"content":"recovered"}}]}"#.into(),
                    )
                }
            }
            _ => (404, "{}".into()),
        })
        .await;

        let p_400 = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::OpenAiCompatible,
            base_400,
            "sk-test",
            "gpt-4.1",
        ));
        let resp = p_400.complete(&req_txt).await.unwrap();
        assert_eq!(resp.content, "recovered");
        assert_eq!(chat_attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn anthropic_sse_captures_signature_delta_and_passes_signed_thinking_to_claude() {
        let mut acc = AnthropicSseAccumulator::new("claude-sonnet-4-6");
        let lines = [
            r#"data: {"type":"message_start","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":100,"cache_read_input_tokens":64}}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Check router."}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-part-1"}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"-part-2"}}"#,
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}"#,
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"src/lib.rs\"}"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
        ];
        for l in lines {
            acc.feed_sse_line(l).unwrap();
        }
        let resp = acc.finish();
        assert_eq!(resp.reasoning_content.as_deref(), Some("Check router."));
        assert_eq!(
            resp.reasoning_signature.as_deref(),
            Some("sig-part-1-part-2")
        );

        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            "https://api.anthropic.com/v1",
            "sk-ant",
            "claude-sonnet-4-6",
        ));
        let req = CompletionRequest {
            model: "claude-sonnet-4-6".into(),
            system_prompt: "sys".into(),
            messages: vec![
                InferenceMessage::text(ModelRole::User, "inspect"),
                // Signed thinking block MUST be passed back to Claude with its signature.
                InferenceMessage {
                    role: ModelRole::Assistant,
                    content: String::new(),
                    images: vec![],
                    files: vec![],
                    reasoning_content: resp.reasoning_content.clone(),
                    reasoning_signature: resp.reasoning_signature.clone(),
                    tool_call_id: None,
                    tool_calls: resp.tool_calls.clone(),
                    is_error: false,
                },
                InferenceMessage::tool_result("toolu_1", "ok", false),
                // Unsigned thinking block on Claude MUST still be omitted safely.
                InferenceMessage {
                    role: ModelRole::Assistant,
                    content: String::new(),
                    images: vec![],
                    files: vec![],
                    reasoning_content: Some("unsigned legacy thought".into()),
                    reasoning_signature: None,
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: "toolu_2".into(),
                        name: "read_file".into(),
                        arguments_json: r#"{"path":"a.rs"}"#.into(),
                    }],
                    is_error: false,
                },
                InferenceMessage::tool_result("toolu_2", "ok", false),
            ],
            tools: BTreeMap::new(),
            enable_reasoning: true,
            reasoning_effort: ReasoningEffort::High,
            max_tokens: None,
            prompt_cache_key: None,
        };
        let payload = provider.build_anthropic_payload(&req, false);
        let msg1_blocks = payload["messages"][1]["content"].as_array().unwrap();
        assert_eq!(msg1_blocks[0]["type"], "thinking");
        assert_eq!(msg1_blocks[0]["thinking"], "Check router.");
        assert_eq!(msg1_blocks[0]["signature"], "sig-part-1-part-2");
        assert_eq!(msg1_blocks[1]["type"], "tool_use");

        let msg3_blocks = payload["messages"][3]["content"].as_array().unwrap();
        assert_eq!(msg3_blocks.len(), 1);
        assert_eq!(msg3_blocks[0]["type"], "tool_use");
    }

    #[test]
    fn responses_sse_captures_encrypted_reasoning_and_replays_with_cache_key() {
        let mut acc = ResponsesSseAccumulator::new("gpt-6.3-astra");
        let lines = [
            r#"data: {"type":"response.created","response":{"model":"gpt-6.3-astra","status":"in_progress"}}"#,
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_abc","encrypted_content":"enc_blob_123","summary":[{"type":"summary_text","text":"Plan kernel"}]}}"#,
            r#"data: {"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_42","name":"read_file","arguments":""}}"#,
            r#"data: {"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1","delta":"{\"path\":"}"#,
            r#"data: {"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1","delta":"\"Cargo.toml\"}"}"#,
            r#"data: {"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_42","name":"read_file","arguments":"{\"path\":\"Cargo.toml\"}"}}"#,
            r#"data: {"type":"response.completed","response":{"model":"gpt-6.3-astra","status":"completed","usage":{"input_tokens":8000,"input_tokens_details":{"cached_tokens":7500},"output_tokens":120,"output_tokens_details":{"reasoning_tokens":80}}}}"#,
        ];
        let mut ready_calls = Vec::new();
        for l in lines {
            for d in acc.feed_sse_line(l).unwrap() {
                if let StreamDelta::ToolCallReady(tc) = d {
                    ready_calls.push(tc);
                }
            }
        }
        assert_eq!(ready_calls.len(), 1);
        assert_eq!(ready_calls[0].id, "call_42");
        assert_eq!(ready_calls[0].name, "read_file");

        let resp = acc.finish();
        assert_eq!(resp.reasoning_content.as_deref(), Some("Plan kernel"));
        assert!(resp.reasoning_signature.is_some());
        assert_eq!(resp.prompt_cache_hit_tokens, Some(7500));
        assert_eq!(resp.usage.unwrap().cache_hit_tokens, 7500);

        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::OpenAiResponses,
            "https://llm.modelhub.online/v1",
            "sk-test",
            "gpt-6.3-astra",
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
        let req = CompletionRequest {
            model: "gpt-6.3-astra".into(),
            system_prompt: "You are Dive.".into(),
            messages: vec![
                InferenceMessage::text(ModelRole::User, "inspect Cargo.toml"),
                InferenceMessage {
                    role: ModelRole::Assistant,
                    content: String::new(),
                    images: vec![],
                    files: vec![],
                    reasoning_content: resp.reasoning_content.clone(),
                    reasoning_signature: resp.reasoning_signature.clone(),
                    tool_call_id: None,
                    tool_calls: resp.tool_calls.clone(),
                    is_error: false,
                },
                InferenceMessage::tool_result("call_42", "[package]\nname=\"demo\"", false),
            ],
            tools,
            enable_reasoning: true,
            reasoning_effort: ReasoningEffort::Medium,
            max_tokens: Some(32_768),
            prompt_cache_key: Some("thread-uuid-1".into()),
        };
        let payload = provider.build_responses_payload(&req, true);
        assert!(payload.get("instructions").is_none());
        assert_eq!(payload["prompt_cache_key"], "thread-uuid-1");
        assert_eq!(payload["text"]["verbosity"], "low");
        assert_eq!(payload["reasoning"]["effort"], "medium");
        assert_eq!(payload["include"][0], "reasoning.encrypted_content");
        assert_eq!(payload["tools"][0]["type"], "function");
        assert_eq!(payload["tools"][0]["name"], "read_file");
        let input = payload["input"].as_array().unwrap();
        // [0] developer system prompt (prefix-cached), [1] user message,
        // [2] replayed encrypted reasoning, [3] function_call, [4] function_call_output
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["text"], "You are Dive.");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[2]["type"], "reasoning");
        assert_eq!(input[2]["id"], "rs_abc");
        assert_eq!(input[2]["encrypted_content"], "enc_blob_123");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["call_id"], "call_42");
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["call_id"], "call_42");
    }
}

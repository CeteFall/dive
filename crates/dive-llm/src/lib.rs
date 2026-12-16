mod provider;
mod repair;
mod sse;

pub use provider::{DeepSeekConfig, DeepSeekProvider, ProviderConfig};
pub use repair::repair_tool_arguments_json;
pub use sse::{AnthropicSseAccumulator, SseAccumulator};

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
                        is_error: false,
                    },
                    InferenceMessage::tool_result("toolu_1", "cargo contents", false),
                    InferenceMessage::tool_result("toolu_2", "file not found", true),
                ],
                tools,
                enable_reasoning: true,
                reasoning_effort: ReasoningEffort::Medium,
                max_tokens: None,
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
                reasoning_content: None,
                tool_call_id: None,
                tool_calls: vec![],
                is_error: false,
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
            for _ in 0..4 {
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
                            "model": "deepseek-flash",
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
            "deepseek-flash",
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
    }

    #[test]
    fn deepseek_messages_payload_passes_back_thinking_and_uses_effort_without_budget_choke() {
        let provider = DeepSeekProvider::new(DeepSeekConfig::with_protocol(
            ProviderProtocol::Anthropic,
            "http://homelab.local:4000/v1",
            "sk-test",
            "deepseek-flash",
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
                model: "deepseek-flash".into(),
                system_prompt: "You are Dive.".into(),
                messages: vec![
                    InferenceMessage::text(ModelRole::User, "Check Cargo.toml"),
                    InferenceMessage {
                        role: ModelRole::Assistant,
                        content: "Reading Cargo.toml.".into(),
                        images: vec![],
                        reasoning_content: Some("Need to inspect workspace dependencies.".into()),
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
            ("http://homelab:4000/v1", "http://homelab:4000/v1/messages"),
            ("http://homelab:4000", "http://homelab:4000/v1/messages"),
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
                "deepseek-flash",
            ));
            assert_eq!(p.anthropic_messages_url(), expected, "base={base}");
        }
    }

    #[test]
    fn anthropic_sse_captures_cache_and_usage_from_message_delta_and_openai_reasoning_tokens() {
        let mut acc = AnthropicSseAccumulator::new("deepseek-flash");
        let lines = [
            r#"data: {"type":"message_start","message":{"model":"deepseek-flash","usage":{"input_tokens":200,"output_tokens":0}}}"#,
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

        let mut oa = SseAccumulator::new("deepseek-flash");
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
        let mut oa = SseAccumulator::new("deepseek-flash");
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
}

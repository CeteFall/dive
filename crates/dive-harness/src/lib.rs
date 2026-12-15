pub mod tools;

use async_trait::async_trait;
use chrono::Utc;
use dive_llm::{CompletionRequest, LlmError, ModelProvider, StreamDelta, ToolSchema};
pub use tools::{ListDirTool, ReadFileTool, RunCommandTool, WriteFileTool, register_default_tools};
use dive_proto::{
    ImageAttachment, InferenceMessage, ModelRole, ReasoningEffort, ThreadEvent, ThreadId, ToolCall,
    ToolResult, TurnId, TurnStreamChunk, WhaleId,
};
use dive_sandbox::{SandboxPolicy, SandboxRunner};
use dive_store::{EventStore, StoreError};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("llm error: {0}")]
    Llm(#[from] LlmError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error("agent loop exceeded maximum steps ({0})")]
    MaxStepsExceeded(usize),
}

pub struct ToolContext<'a> {
    pub sandbox: &'a dyn SandboxRunner,
    pub policy: &'a SandboxPolicy,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn schema(&self) -> ToolSchema;
    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String>;
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.schema().name;
        self.tools.insert(name, tool);
    }

    pub fn schemas(&self) -> BTreeMap<String, ToolSchema> {
        self.tools
            .iter()
            .map(|(k, v)| (k.clone(), v.schema()))
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }
}

/// Pure, trait-injected Agent orchestration engine (Layer 2).
/// Never directly spawns OS processes or opens network sockets.
pub struct HarnessEngine {
    provider: Arc<dyn ModelProvider>,
    sandbox: Arc<dyn SandboxRunner>,
    store: Arc<dyn EventStore>,
    registry: ToolRegistry,
    system_prompt: String,
    model: String,
    reasoning_effort: ReasoningEffort,
    max_steps: Option<usize>,
}

impl HarnessEngine {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        sandbox: Arc<dyn SandboxRunner>,
        store: Arc<dyn EventStore>,
        registry: ToolRegistry,
        system_prompt: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            sandbox,
            store,
            registry,
            system_prompt: system_prompt.into(),
            model: model.into(),
            reasoning_effort: ReasoningEffort::Medium,
            max_steps: None,
        }
    }

    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Optional upper bound on tool-loop steps per turn. `None` (default) lets the agent run
    /// until the model finishes naturally or the user cancels, matching `deepseek-harness` / T3.
    pub fn with_max_steps(mut self, max_steps: Option<usize>) -> Self {
        self.max_steps = max_steps;
        self
    }

    pub async fn run_turn(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        policy: &SandboxPolicy,
    ) -> Result<String, HarnessError> {
        self.run_turn_streaming_with_images(thread_id, author, prompt, Vec::new(), policy, &|_| {})
            .await
    }

    pub async fn run_turn_with_images(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        images: Vec<ImageAttachment>,
        policy: &SandboxPolicy,
    ) -> Result<String, HarnessError> {
        self.run_turn_streaming_with_images(thread_id, author, prompt, images, policy, &|_| {})
            .await
    }

    pub async fn run_turn_streaming(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        policy: &SandboxPolicy,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<String, HarnessError> {
        self.run_turn_streaming_with_images(thread_id, author, prompt, Vec::new(), policy, on_chunk)
            .await
    }

    pub async fn run_turn_streaming_with_images(
        &self,
        thread_id: ThreadId,
        author: WhaleId,
        prompt: impl Into<String>,
        images: Vec<ImageAttachment>,
        policy: &SandboxPolicy,
        on_chunk: &(dyn Fn(TurnStreamChunk) + Send + Sync),
    ) -> Result<String, HarnessError> {
        let turn_id = TurnId::new();
        let prompt_str = prompt.into();

        self.store.append_event(
            thread_id,
            &ThreadEvent::UserMessage {
                thread_id,
                turn_id,
                author,
                content: prompt_str,
                images,
                timestamp: Utc::now(),
            },
        )?;

        let mut step = 0usize;
        loop {
            if let Some(limit) = self.max_steps {
                if step >= limit {
                    // Graceful final tool-less synthesis before reporting step-cap exhaustion.
                    on_chunk(TurnStreamChunk::StepStarted { step });
                    let history = self.store.load_events(thread_id)?;
                    let mut messages = events_to_messages(&history, turn_id);
                    messages.push(InferenceMessage {
                        role: ModelRole::User,
                        content: "You have reached the step budget for this turn. Stop calling tools and provide a concise final response summarizing what you found so far.".into(),
                        images: vec![],
                        reasoning_content: None,
                        tool_call_id: None,
                        tool_calls: vec![],
                    });
                    if let Ok(resp) = self
                        .provider
                        .complete_stream(
                            &CompletionRequest {
                                model: self.model.clone(),
                                system_prompt: self.system_prompt.clone(),
                                messages,
                                tools: BTreeMap::new(),
                                enable_reasoning: self.reasoning_effort != ReasoningEffort::Off,
                                reasoning_effort: self.reasoning_effort,
                                max_tokens: None,
                            },
                            &|delta| match delta {
                                StreamDelta::Reasoning(s) => {
                                    on_chunk(TurnStreamChunk::ReasoningDelta(s))
                                }
                                StreamDelta::Content(s) => {
                                    on_chunk(TurnStreamChunk::ContentDelta(s))
                                }
                                StreamDelta::CacheHitTokens(_) => {}
                            },
                        )
                        .await
                    {
                        if !resp.content.trim().is_empty() {
                            self.store.append_event(
                                thread_id,
                                &ThreadEvent::AssistantMessage {
                                    thread_id,
                                    turn_id,
                                    content: resp.content.clone(),
                                    reasoning_summary: resp.reasoning_content,
                                    timestamp: Utc::now(),
                                },
                            )?;
                            return Ok(resp.content);
                        }
                    }
                    return Err(HarnessError::MaxStepsExceeded(limit));
                }
            }

            on_chunk(TurnStreamChunk::StepStarted { step });
            let history = self.store.load_events(thread_id)?;
            let messages = events_to_messages(&history, turn_id);

            let resp = self
                .provider
                .complete_stream(
                    &CompletionRequest {
                        model: self.model.clone(),
                        system_prompt: self.system_prompt.clone(),
                        messages,
                        tools: self.registry.schemas(),
                        enable_reasoning: self.reasoning_effort != ReasoningEffort::Off,
                        reasoning_effort: self.reasoning_effort,
                        max_tokens: None,
                    },
                    &|delta| match delta {
                        StreamDelta::Reasoning(s) => on_chunk(TurnStreamChunk::ReasoningDelta(s)),
                        StreamDelta::Content(s) => on_chunk(TurnStreamChunk::ContentDelta(s)),
                        StreamDelta::CacheHitTokens(_) => {}
                    },
                )
                .await?;

            if resp.tool_calls.is_empty() {
                self.store.append_event(
                    thread_id,
                    &ThreadEvent::AssistantMessage {
                        thread_id,
                        turn_id,
                        content: resp.content.clone(),
                        reasoning_summary: resp.reasoning_content,
                        timestamp: Utc::now(),
                    },
                )?;
                return Ok(resp.content);
            }

            let step_brief = {
                let trimmed = resp.content.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            };
            let step_reasoning = resp.reasoning_content.clone();
            for (idx, call) in resp.tool_calls.iter().enumerate() {
                on_chunk(TurnStreamChunk::ToolInvoked(call.clone()));
                self.store.append_event(
                    thread_id,
                    &ThreadEvent::ToolInvoked {
                        thread_id,
                        turn_id,
                        call: call.clone(),
                        brief: if idx == 0 { step_brief.clone() } else { None },
                        reasoning_content: if idx == 0 {
                            step_reasoning.clone()
                        } else {
                            None
                        },
                        timestamp: Utc::now(),
                    },
                )?;
            }

            for call in &resp.tool_calls {
                let result = self.execute_tool_call(call, policy).await;
                on_chunk(TurnStreamChunk::ToolCompleted(result.clone()));
                self.store.append_event(
                    thread_id,
                    &ThreadEvent::ToolCompleted {
                        thread_id,
                        turn_id,
                        result,
                        timestamp: Utc::now(),
                    },
                )?;
            }

            step += 1;
        }
    }

    async fn execute_tool_call(&self, call: &ToolCall, policy: &SandboxPolicy) -> ToolResult {
        let Some(tool) = self.registry.get(&call.name) else {
            return ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: format!("unknown tool: {}", call.name),
                is_error: true,
            };
        };

        let args: Value = serde_json::from_str(&call.arguments_json).unwrap_or(Value::Null);
        let ctx = ToolContext {
            sandbox: self.sandbox.as_ref(),
            policy,
        };
        match tool.execute(&ctx, args).await {
            Ok(output) => ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output,
                is_error: false,
            },
            Err(err) => ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: err,
                is_error: true,
            },
        }
    }
}

/// Converts persisted Thread events into DeepSeek-compliant OpenAI messages:
/// - Within the active `current_turn_id`, preserves `reasoning_content` on assistant `tool_calls`
///   messages (required by DeepSeek thinking mode).
/// - Across completed previous turns (`turn_id != current_turn_id`), omits old `reasoning_content`
///   to maximize DeepSeek prefix cache hits and avoid reasoning drift.
fn events_to_messages(events: &[ThreadEvent], current_turn_id: TurnId) -> Vec<InferenceMessage> {
    let mut out: Vec<InferenceMessage> = Vec::new();
    let mut pending_calls: Vec<ToolCall> = Vec::new();
    let mut pending_brief: Option<String> = None;
    let mut pending_reasoning: Option<String> = None;
    let mut pending_turn: Option<TurnId> = None;

    let flush_calls = |out: &mut Vec<InferenceMessage>,
                       pending: &mut Vec<ToolCall>,
                       brief: &mut Option<String>,
                       reasoning: &mut Option<String>,
                       p_turn: &mut Option<TurnId>| {
        if !pending.is_empty() {
            let keep_reasoning = *p_turn == Some(current_turn_id);
            let rc = if keep_reasoning {
                Some(reasoning.take().unwrap_or_default())
            } else {
                reasoning.take();
                None
            };
            out.push(InferenceMessage {
                role: ModelRole::Assistant,
                content: brief.take().unwrap_or_default(),
                images: vec![],
                reasoning_content: rc,
                tool_call_id: None,
                tool_calls: std::mem::take(pending),
            });
            *p_turn = None;
        }
    };

    for ev in events {
        match ev {
            ThreadEvent::ToolInvoked {
                turn_id,
                call,
                brief,
                reasoning_content,
                ..
            } => {
                if pending_turn.is_some() && pending_turn != Some(*turn_id) {
                    flush_calls(
                        &mut out,
                        &mut pending_calls,
                        &mut pending_brief,
                        &mut pending_reasoning,
                        &mut pending_turn,
                    );
                }
                pending_turn = Some(*turn_id);
                if pending_brief.is_none() && brief.is_some() {
                    pending_brief = brief.clone();
                }
                if pending_reasoning.is_none() && reasoning_content.is_some() {
                    pending_reasoning = reasoning_content.clone();
                }
                pending_calls.push(call.clone());
            }
            ThreadEvent::ToolCompleted { result, .. } => {
                flush_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_brief,
                    &mut pending_reasoning,
                    &mut pending_turn,
                );
                out.push(InferenceMessage {
                    role: ModelRole::Tool,
                    content: result.output.clone(),
                    images: vec![],
                    reasoning_content: None,
                    tool_call_id: Some(result.tool_call_id.clone()),
                    tool_calls: vec![],
                });
            }
            ThreadEvent::UserMessage {
                content, images, ..
            } => {
                flush_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_brief,
                    &mut pending_reasoning,
                    &mut pending_turn,
                );
                out.push(InferenceMessage {
                    role: ModelRole::User,
                    content: content.clone(),
                    images: images.clone(),
                    reasoning_content: None,
                    tool_call_id: None,
                    tool_calls: vec![],
                });
            }
            ThreadEvent::AssistantMessage { content, .. } => {
                flush_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_brief,
                    &mut pending_reasoning,
                    &mut pending_turn,
                );
                out.push(InferenceMessage {
                    role: ModelRole::Assistant,
                    content: content.clone(),
                    images: vec![],
                    reasoning_content: None,
                    tool_call_id: None,
                    tool_calls: vec![],
                });
            }
            ThreadEvent::ReasoningDelta { .. } => {}
        }
    }
    flush_calls(
        &mut out,
        &mut pending_calls,
        &mut pending_brief,
        &mut pending_reasoning,
        &mut pending_turn,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::InferenceResponse;
    use dive_sandbox::LocalProcessSandbox;
    use dive_store::SqliteStore;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockDeepSeek {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ModelProvider for MockDeepSeek {
        async fn complete(&self, _req: &CompletionRequest) -> Result<InferenceResponse, LlmError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(InferenceResponse {
                    model: "deepseek-reasoner".into(),
                    content: String::new(),
                    reasoning_content: Some("Need to call echo tool first.".into()),
                    tool_calls: vec![ToolCall {
                        id: "tc_1".into(),
                        name: "echo".into(),
                        arguments_json: r#"{"text":"whale-splash"}"#.into(),
                    }],
                    prompt_cache_hit_tokens: Some(512),
                })
            } else {
                Ok(InferenceResponse {
                    model: "deepseek-reasoner".into(),
                    content: "Done! Tool returned whale-splash.".into(),
                    reasoning_content: Some("Tool succeeded.".into()),
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: Some(640),
                })
            }
        }
    }

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: "echo".into(),
                description: "Echo input text".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
            Ok(args["text"].as_str().unwrap_or_default().to_string())
        }
    }

    #[tokio::test]
    async fn harness_executes_tool_loop_and_persists_events() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let provider = Arc::new(MockDeepSeek {
            calls: AtomicUsize::new(0),
        });
        let sandbox = Arc::new(LocalProcessSandbox);
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));

        let engine = HarnessEngine::new(
            provider,
            sandbox,
            store.clone(),
            registry,
            "You are Dive.",
            "deepseek-reasoner",
        );

        let tid = ThreadId::new();
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp"));
        let answer = engine
            .run_turn(tid, WhaleId("11".repeat(32)), "Say hi", &policy)
            .await
            .unwrap();

        assert_eq!(answer, "Done! Tool returned whale-splash.");
        let events = store.load_events(tid).unwrap();
        assert_eq!(events.len(), 4); // UserMessage, ToolInvoked, ToolCompleted, AssistantMessage
    }

    #[tokio::test]
    async fn builtin_tools_write_read_list_and_block_worktree_escape() {
        let dir = std::env::temp_dir().join(format!("dive-harness-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            sandbox: &sandbox,
            policy: &policy,
        };

        let mut registry = ToolRegistry::new();
        register_default_tools(&mut registry);

        // Write a file inside worktree.
        let write = registry.get("write_file").unwrap();
        let res = write
            .execute(
                &ctx,
                serde_json::json!({"path": "src/whale.txt", "content": "line1\nline2\nline3\n"}),
            )
            .await
            .unwrap();
        assert!(res.contains("wrote"));

        // Read specific line range back.
        let read = registry.get("read_file").unwrap();
        let content = read
            .execute(
                &ctx,
                serde_json::json!({"path": "src/whale.txt", "start_line": 2, "end_line": 2}),
            )
            .await
            .unwrap();
        assert_eq!(content, "2: line2");

        // List directory.
        let list = registry.get("list_dir").unwrap();
        let entries = list
            .execute(&ctx, serde_json::json!({"path": "src"}))
            .await
            .unwrap();
        assert_eq!(entries, "whale.txt");

        // Attempt path escape MUST fail.
        let escaped = read
            .execute(&ctx, serde_json::json!({"path": "../../../etc/passwd"}))
            .await;
        assert!(escaped.is_err());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn harness_persists_and_forwards_user_images_to_provider() {
        struct VisionCheckProvider {
            saw_image: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl ModelProvider for VisionCheckProvider {
            async fn complete(&self, req: &CompletionRequest) -> Result<InferenceResponse, LlmError> {
                if let Some(first) = req.messages.first() {
                    if first.images.len() == 1
                        && first.images[0].media_type == "image/png"
                        && first.images[0].data_base64 == "iVBORw0KGgo="
                    {
                        self.saw_image.store(true, Ordering::SeqCst);
                    }
                }
                Ok(InferenceResponse {
                    model: "vision-test".into(),
                    content: "I see your PNG screenshot.".into(),
                    reasoning_content: None,
                    tool_calls: vec![],
                    prompt_cache_hit_tokens: None,
                })
            }
        }

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let provider = Arc::new(VisionCheckProvider {
            saw_image: std::sync::atomic::AtomicBool::new(false),
        });
        let engine = HarnessEngine::new(
            provider.clone(),
            Arc::new(LocalProcessSandbox),
            store.clone(),
            ToolRegistry::new(),
            "You are Dive.",
            "vision-test",
        );

        let tid = ThreadId::new();
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp"));
        let answer = engine
            .run_turn_with_images(
                tid,
                WhaleId("22".repeat(32)),
                "What is in this image?",
                vec![ImageAttachment {
                    media_type: "image/png".into(),
                    data_base64: "iVBORw0KGgo=".into(),
                    filename: Some("ui.png".into()),
                }],
                &policy,
            )
            .await
            .unwrap();

        assert_eq!(answer, "I see your PNG screenshot.");
        assert!(provider.saw_image.load(Ordering::SeqCst));

        let events = store.load_events(tid).unwrap();
        match &events[0] {
            ThreadEvent::UserMessage { images, .. } => {
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].filename.as_deref(), Some("ui.png"));
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }
}

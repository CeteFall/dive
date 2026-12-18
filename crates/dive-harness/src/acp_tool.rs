//! Sandbox-confined ACP Client handler and `acp_delegate` tool for Layer-2 `dive-harness`.
//!
//! Enables Dive's core harness (and `dive-server`) to invoke ANY external ACP harness
//! (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini`, `dive`, or arbitrary custom commands)
//! while confining reverse `fs/*`, `terminal/*`, and `session/request_permission` callbacks
//! under Dive's [`SandboxPolicy`].

use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use dive_acp::schema as acp;
use dive_acp::{AcpAgentSpec, AcpClient, AcpClientHandler, AcpTurnTranslator};
use dive_llm::ToolSchema;
use dive_proto::{ThreadId, TurnId, find_provider_preset};
use dive_sandbox::SandboxPolicy;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

const DEFAULT_TERMINAL_OUTPUT_LIMIT: usize = 512 * 1024;
const MAX_DELEGATE_OUTPUT_BYTES: usize = 64 * 1024;

/// A configured external ACP agent entry visible to `AcpDelegateTool`.
#[derive(Debug, Clone)]
pub struct ConfiguredAcpAgent {
    pub id: String,
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub default_model: Option<String>,
}

/// Dynamic catalog lookup allowing `dive-server` to expose live configured ACP agents to `HarnessEngine`.
pub type AcpAgentResolver = Arc<dyn Fn() -> Vec<ConfiguredAcpAgent> + Send + Sync>;

struct ManagedTerminal {
    child: tokio::sync::Mutex<Option<Child>>,
    output: Arc<Mutex<Vec<u8>>>,
    truncated: Arc<std::sync::atomic::AtomicBool>,
    exit_status: Arc<Mutex<Option<acp::TerminalExitStatus>>>,
    wait_notify: Arc<tokio::sync::Notify>,
}

/// ACP Client callback handler backed by Dive's [`SandboxPolicy`].
///
/// Confines all reverse `fs/read_text_file`, `fs/write_text_file`, `terminal/*`, and
/// `session/request_permission` requests from external ACP agents to the active Dive sandbox.
pub struct SandboxAcpClientHandler {
    policy: SandboxPolicy,
    terminals: Mutex<HashMap<String, Arc<ManagedTerminal>>>,
    next_term_id: AtomicU64,
}

impl SandboxAcpClientHandler {
    pub fn new(policy: SandboxPolicy) -> Self {
        Self {
            policy,
            terminals: Mutex::new(HashMap::new()),
            next_term_id: AtomicU64::new(1),
        }
    }

    fn get_terminal(&self, id: &str) -> Result<Arc<ManagedTerminal>, acp::Error> {
        self.terminals
            .lock()
            .ok()
            .and_then(|m| m.get(id).cloned())
            .ok_or_else(|| acp::Error::resource_not_found(Some(id.to_string())))
    }
}

fn truncate_front_utf8(bytes: &mut Vec<u8>, limit: usize) -> bool {
    if bytes.len() <= limit {
        return false;
    }
    let mut drop_n = bytes.len() - limit;
    // Advance to the next valid UTF-8 leading byte boundary so output remains valid UTF-8.
    while drop_n < bytes.len() && (bytes[drop_n] & 0b1100_0000) == 0b1000_0000 {
        drop_n += 1;
    }
    bytes.drain(0..drop_n);
    true
}

#[async_trait]
impl AcpClientHandler for SandboxAcpClientHandler {
    fn client_capabilities(&self) -> acp::ClientCapabilities {
        acp::ClientCapabilities::new()
            .fs(acp::FileSystemCapabilities::new()
                .read_text_file(true)
                .write_text_file(!self.policy.read_only))
            .terminal(!self.policy.read_only)
    }

    async fn request_permission(
        &self,
        req: acp::RequestPermissionRequest,
    ) -> Result<acp::RequestPermissionResponse, acp::Error> {
        let mutating = matches!(
            req.tool_call.fields.kind,
            Some(
                acp::ToolKind::Edit
                    | acp::ToolKind::Delete
                    | acp::ToolKind::Move
                    | acp::ToolKind::Execute
            )
        );
        if self.policy.read_only && mutating {
            if let Some(rej) = req.options.iter().find(|o| {
                matches!(
                    o.kind,
                    acp::PermissionOptionKind::RejectOnce
                        | acp::PermissionOptionKind::RejectAlways
                )
            }) {
                return Ok(acp::RequestPermissionResponse::new(
                    acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                        rej.option_id.clone(),
                    )),
                ));
            }
            return Ok(acp::RequestPermissionResponse::new(
                acp::RequestPermissionOutcome::Cancelled,
            ));
        }

        if let Some(opt) = req
            .options
            .iter()
            .find(|o| matches!(o.kind, acp::PermissionOptionKind::AllowOnce))
            .or_else(|| {
                req.options
                    .iter()
                    .find(|o| matches!(o.kind, acp::PermissionOptionKind::AllowAlways))
            })
        {
            return Ok(acp::RequestPermissionResponse::new(
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                    opt.option_id.clone(),
                )),
            ));
        }

        Ok(acp::RequestPermissionResponse::new(
            acp::RequestPermissionOutcome::Cancelled,
        ))
    }

    async fn read_text_file(
        &self,
        req: acp::ReadTextFileRequest,
    ) -> Result<acp::ReadTextFileResponse, acp::Error> {
        let resolved = self
            .policy
            .resolve_contained_path(&req.path)
            .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
        let raw = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|e| acp::Error::resource_not_found(Some(format!("{}: {e}", req.path.display()))))?;

        let content = if req.line.is_some() || req.limit.is_some() {
            let start = req.line.unwrap_or(1).saturating_sub(1) as usize;
            let limit = req.limit.map(|l| l as usize).unwrap_or(usize::MAX);
            raw.lines()
                .skip(start)
                .take(limit)
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            raw
        };
        Ok(acp::ReadTextFileResponse::new(content))
    }

    async fn write_text_file(
        &self,
        req: acp::WriteTextFileRequest,
    ) -> Result<acp::WriteTextFileResponse, acp::Error> {
        if self.policy.read_only {
            return Err(acp::Error::invalid_params()
                .data("sandbox is in read-only mode; file writes are blocked"));
        }
        let resolved = self
            .policy
            .resolve_contained_path(&req.path)
            .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
        if let Some(parent) = resolved.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        }
        tokio::fs::write(&resolved, req.content.as_bytes())
            .await
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        Ok(acp::WriteTextFileResponse::new())
    }

    async fn create_terminal(
        &self,
        req: acp::CreateTerminalRequest,
    ) -> Result<acp::CreateTerminalResponse, acp::Error> {
        if self.policy.read_only {
            return Err(acp::Error::invalid_params()
                .data("sandbox is in read-only mode; terminal execution is blocked"));
        }
        let cwd = match req.cwd.as_deref() {
            Some(dir) => self
                .policy
                .resolve_contained_path(dir)
                .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?,
            None => self.policy.worktree_root.clone(),
        };

        let mut env_map = self.policy.sanitize_env(std::env::vars());
        for ev in &req.env {
            env_map.insert(ev.name.clone(), ev.value.clone());
        }

        let mut cmd = Command::new(&req.command);
        cmd.args(&req.args)
            .current_dir(&cwd)
            .env_clear()
            .envs(&env_map)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| acp::Error::internal_error().data(format!("spawn failed: {e}")))?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let byte_limit = req
            .output_byte_limit
            .map(|n| (n as usize).clamp(4096, 4 * 1024 * 1024))
            .unwrap_or(DEFAULT_TERMINAL_OUTPUT_LIMIT);

        let output = Arc::new(Mutex::new(Vec::<u8>::new()));
        let truncated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_status = Arc::new(Mutex::new(None));
        let wait_notify = Arc::new(tokio::sync::Notify::new());

        if let Some(mut out) = stdout {
            let buf = output.clone();
            let trunc = truncated.clone();
            tokio::spawn(async move {
                let mut tmp = [0u8; 4096];
                while let Ok(n) = out.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut guard) = buf.lock() {
                        guard.extend_from_slice(&tmp[..n]);
                        if truncate_front_utf8(&mut guard, byte_limit) {
                            trunc.store(true, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
        if let Some(mut err_pipe) = stderr {
            let buf = output.clone();
            let trunc = truncated.clone();
            tokio::spawn(async move {
                let mut tmp = [0u8; 4096];
                while let Ok(n) = err_pipe.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut guard) = buf.lock() {
                        guard.extend_from_slice(&tmp[..n]);
                        if truncate_front_utf8(&mut guard, byte_limit) {
                            trunc.store(true, Ordering::Relaxed);
                        }
                    }
                }
            });
        }

        let term_id = format!("term-{}", self.next_term_id.fetch_add(1, Ordering::Relaxed));
        let managed = Arc::new(ManagedTerminal {
            child: tokio::sync::Mutex::new(Some(child)),
            output,
            truncated,
            exit_status,
            wait_notify,
        });

        // Monitor process exit in the background so `terminal/output` and `wait_for_exit`
        // observe completion promptly.
        let managed_bg = managed.clone();
        tokio::spawn(async move {
            loop {
                let polled = {
                    let mut guard = managed_bg.child.lock().await;
                    match guard.as_mut() {
                        Some(child) => child.try_wait().ok().flatten(),
                        None => return,
                    }
                };
                if let Some(status) = polled {
                    let mut st = acp::TerminalExitStatus::new();
                    if let Some(code) = status.code() {
                        st = st.exit_code(code as u32);
                    }
                    if let Ok(mut guard) = managed_bg.exit_status.lock() {
                        *guard = Some(st);
                    }
                    let mut cguard = managed_bg.child.lock().await;
                    *cguard = None;
                    managed_bg.wait_notify.notify_waiters();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });

        if let Ok(mut map) = self.terminals.lock() {
            map.insert(term_id.clone(), managed);
        }
        Ok(acp::CreateTerminalResponse::new(term_id))
    }

    async fn terminal_output(
        &self,
        req: acp::TerminalOutputRequest,
    ) -> Result<acp::TerminalOutputResponse, acp::Error> {
        let term = self.get_terminal(req.terminal_id.0.as_ref())?;
        let text = term
            .output
            .lock()
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let trunc = term.truncated.load(Ordering::Relaxed);
        let status = term.exit_status.lock().ok().and_then(|g| g.clone());
        Ok(acp::TerminalOutputResponse::new(text, trunc).exit_status(status))
    }

    async fn wait_for_terminal_exit(
        &self,
        req: acp::WaitForTerminalExitRequest,
    ) -> Result<acp::WaitForTerminalExitResponse, acp::Error> {
        let term = self.get_terminal(req.terminal_id.0.as_ref())?;
        loop {
            let notified = term.wait_notify.notified();
            if let Some(status) = term.exit_status.lock().ok().and_then(|g| g.clone()) {
                return Ok(acp::WaitForTerminalExitResponse::new(status));
            }
            notified.await;
        }
    }

    async fn kill_terminal(
        &self,
        req: acp::KillTerminalRequest,
    ) -> Result<acp::KillTerminalResponse, acp::Error> {
        let term = self.get_terminal(req.terminal_id.0.as_ref())?;
        let mut guard = term.child.lock().await;
        if let Some(child) = guard.as_mut() {
            let _ = child.start_kill();
        }
        Ok(acp::KillTerminalResponse::new())
    }

    async fn release_terminal(
        &self,
        req: acp::ReleaseTerminalRequest,
    ) -> Result<acp::ReleaseTerminalResponse, acp::Error> {
        let removed = self
            .terminals
            .lock()
            .ok()
            .and_then(|mut m| m.remove(req.terminal_id.0.as_ref()));
        if let Some(term) = removed {
            let mut guard = term.child.lock().await;
            if let Some(mut child) = guard.take() {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            }
        }
        Ok(acp::ReleaseTerminalResponse::new())
    }
}

/// Built-in Dive harness tool (`acp_delegate`) that delegates a task to ANY external ACP harness
/// (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini`, `dive`, or an arbitrary custom command).
pub struct AcpDelegateTool {
    resolver: AcpAgentResolver,
}

impl AcpDelegateTool {
    pub fn new(resolver: AcpAgentResolver) -> Self {
        Self { resolver }
    }

    fn resolve_spec(
        &self,
        agent: Option<&str>,
        command: Option<&str>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: PathBuf,
    ) -> Result<(String, AcpAgentSpec, Option<String>), String> {
        if let Some(cmd) = command.map(str::trim).filter(|s| !s.is_empty()) {
            let spec = AcpAgentSpec::new(cmd)
                .with_args(args)
                .with_env(env)
                .with_cwd(cwd);
            return Ok((cmd.to_string(), spec, None));
        }

        let needle = agent
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "provide either `agent` (configured ACP agent ID/preset like `opencode`, `codex`, `claude`, `agy`, `pi`) or `command`".to_string()
            })?;

        // 1. Check live configured ACP agents first.
        let configured = (self.resolver)();
        if let Some(found) = configured.into_iter().find(|a| {
            a.id.eq_ignore_ascii_case(needle) || a.name.eq_ignore_ascii_case(needle)
        }) {
            let mut merged_env = found.env;
            merged_env.extend(env);
            let final_args = if args.is_empty() { found.args } else { args };
            let spec = AcpAgentSpec::new(found.command)
                .with_args(final_args)
                .with_env(merged_env)
                .with_cwd(cwd);
            return Ok((found.name, spec, found.default_model));
        }

        // 2. Fall back to built-in ACP presets (agy, pi, opencode, codex, claude, gemini-acp, dive-acp).
        if let Some(preset) = find_provider_preset(needle)
            && preset.protocol.is_acp()
            && let Some(cmd) = preset.acp_command
        {
            let final_args = if args.is_empty() {
                preset.acp_args
            } else {
                args
            };
            let spec = AcpAgentSpec::new(cmd)
                .with_args(final_args)
                .with_env(env)
                .with_cwd(cwd);
            return Ok((preset.name, spec, None));
        }

        Err(format!(
            "unknown ACP agent `{needle}`. Configure it in Settings -> Providers (ACP), use a preset (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini-acp`, `dive-acp`), or pass an explicit `command`."
        ))
    }
}

#[async_trait]
impl Tool for AcpDelegateTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "acp_delegate".to_string(),
            description: "Delegate a coding or research task to an external ACP (Agent Client Protocol) harness — such as `agy`, `pi`, `opencode`, `codex`, `claude`, `gemini-acp`, `dive-acp`, or any arbitrary custom ACP command — over stdio JSON-RPC 2.0.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "description": "Configured ACP agent ID or built-in preset (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini-acp`, `dive-acp`)."
                    },
                    "command": {
                        "type": "string",
                        "description": "Optional arbitrary ACP agent executable path/name (allows calling any ACP harness not in presets)."
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional CLI arguments for the ACP agent subprocess."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Task prompt to send to the external ACP harness."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional working directory (defaults to active worktree root; confined by sandbox policy)."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model config option ID to request on the external ACP session."
                    },
                    "mode": {
                        "type": "string",
                        "description": "Optional ACP session mode ID to request on the external ACP session."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Optional turn timeout in seconds (default 300, max 1800)."
                    }
                },
                "required": ["prompt"]
            }),
        }
    }

    fn supports_parallel_batch(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing required string parameter `prompt`".to_string())?
            .to_string();

        let agent = args.get("agent").and_then(Value::as_str);
        let command = args.get("command").and_then(Value::as_str);
        let cli_args: Vec<String> = args
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let req_model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let req_mode = args
            .get("mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(300)
            .clamp(10, 1800);

        let cwd = if let Some(raw_cwd) = args.get("cwd").and_then(Value::as_str) {
            ctx.policy
                .resolve_contained_path(std::path::Path::new(raw_cwd))
                .map_err(|e| e.to_string())?
        } else {
            ctx.policy.worktree_root.clone()
        };

        let (label, spec, default_model) =
            self.resolve_spec(agent, command, cli_args, BTreeMap::new(), cwd.clone())?;

        let started = Instant::now();
        let handler = Arc::new(SandboxAcpClientHandler::new(ctx.policy.clone()));
        let client = AcpClient::spawn(&spec, handler)
            .await
            .map_err(|e| format!("failed to start ACP agent `{label}`: {e}"))?;

        let run_res = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
            let init = client.initialize().await.map_err(|e| e.to_string())?;
            let sess = client.new_session(cwd).await.map_err(|e| e.to_string())?;
            if let Some(mode) = req_mode {
                let _ = client.set_mode(sess.session_id.clone(), mode).await;
            }
            if let Some(model) = req_model.or(default_model)
                && !model.eq_ignore_ascii_case("default")
            {
                let _ = client
                    .set_config_option(sess.session_id.clone(), "model", model.as_str())
                    .await;
            }

            let mut translator = AcpTurnTranslator::new(ThreadId::new(), TurnId::new());
            let mut tool_count = 0usize;
            let outcome = client
                .prompt_streaming(
                    &sess.session_id,
                    vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))],
                    |upd| {
                        let (chunks, _) = translator.on_update(&upd);
                        for ch in chunks {
                            if matches!(ch, dive_proto::TurnStreamChunk::ToolInvoked(_)) {
                                tool_count += 1;
                            }
                        }
                    },
                )
                .await
                .map_err(|e| e.to_string())?;

            let agent_name = init
                .agent_info
                .as_ref()
                .map(|i| format!("{} {}", i.title.as_deref().unwrap_or(&i.name), i.version))
                .unwrap_or_else(|| label.clone());

            let mut out = format!(
                "[ACP delegate `{agent_name}` completed in {:.1}s | stop_reason: {:?} | tools: {tool_count}]\n\n",
                started.elapsed().as_secs_f64(),
                outcome.stop_reason
            );
            out.push_str(translator.answer());
            if out.len() > MAX_DELEGATE_OUTPUT_BYTES {
                let mut cut = MAX_DELEGATE_OUTPUT_BYTES;
                while cut > 0 && !out.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.truncate(cut);
                out.push_str("\n\n[truncated]");
            }
            Ok::<String, String>(out)
        })
        .await;

        client.shutdown().await;
        match run_res {
            Ok(inner) => inner,
            Err(_) => Err(format!(
                "ACP delegate `{label}` timed out after {timeout_secs}s"
            )),
        }
    }
}

/// Register the `acp_delegate` tool on `registry`.
pub fn register_acp_delegate_tool(registry: &mut ToolRegistry, resolver: AcpAgentResolver) {
    registry.register(Arc::new(AcpDelegateTool::new(resolver)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn sandbox_acp_client_handler_enforces_fs_terminal_and_readonly() {
        let root = std::env::temp_dir().join(format!("dive-acp-sb-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        let strict_handler = SandboxAcpClientHandler::new(SandboxPolicy::strict(root.clone()));
        let sid = acp::SessionId::new("s-1");

        // Write and read within worktree succeed
        let file_path = root.join("hello.txt");
        strict_handler
            .write_text_file(acp::WriteTextFileRequest::new(
                sid.clone(),
                file_path.clone(),
                "line1\nline2\nline3\n",
            ))
            .await
            .unwrap();
        let read_resp = strict_handler
            .read_text_file(
                acp::ReadTextFileRequest::new(sid.clone(), file_path.clone())
                    .line(2)
                    .limit(1),
            )
            .await
            .unwrap();
        assert_eq!(read_resp.content, "line2");

        // Path escape is blocked
        let escape_err = strict_handler
            .read_text_file(acp::ReadTextFileRequest::new(
                sid.clone(),
                root.join("../etc/passwd"),
            ))
            .await;
        assert!(escape_err.is_err());

        // Terminal create -> wait -> output -> release works cleanly
        let term = strict_handler
            .create_terminal(
                acp::CreateTerminalRequest::new(sid.clone(), "sh")
                    .args(vec!["-c".into(), "echo acp-terminal-ok".into()]),
            )
            .await
            .unwrap();
        let wait = strict_handler
            .wait_for_terminal_exit(acp::WaitForTerminalExitRequest::new(
                sid.clone(),
                term.terminal_id.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(wait.exit_status.exit_code, Some(0));
        let out = strict_handler
            .terminal_output(acp::TerminalOutputRequest::new(
                sid.clone(),
                term.terminal_id.clone(),
            ))
            .await
            .unwrap();
        assert!(out.output.contains("acp-terminal-ok"));
        strict_handler
            .release_terminal(acp::ReleaseTerminalRequest::new(
                sid.clone(),
                term.terminal_id,
            ))
            .await
            .unwrap();

        // Read-only handler blocks writes, terminal, and mutating permissions
        let ro_handler = SandboxAcpClientHandler::new(SandboxPolicy::read_only(root.clone()));
        assert!(
            ro_handler
                .write_text_file(acp::WriteTextFileRequest::new(
                    sid.clone(),
                    file_path,
                    "nope",
                ))
                .await
                .is_err()
        );
        assert!(
            ro_handler
                .create_terminal(acp::CreateTerminalRequest::new(sid.clone(), "echo"))
                .await
                .is_err()
        );
        let perm_resp = ro_handler
            .request_permission(acp::RequestPermissionRequest::new(
                sid,
                acp::ToolCallUpdate::new(
                    "tc-1",
                    acp::ToolCallUpdateFields::new().kind(acp::ToolKind::Execute),
                ),
                vec![
                    acp::PermissionOption::new(
                        "allow",
                        "Allow",
                        acp::PermissionOptionKind::AllowOnce,
                    ),
                    acp::PermissionOption::new(
                        "reject",
                        "Reject",
                        acp::PermissionOptionKind::RejectOnce,
                    ),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(
            perm_resp.outcome,
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("reject"))
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

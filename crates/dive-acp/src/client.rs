//! ACP v1 Client (`AcpClient`, `AcpAgentSpec`, `AcpClientHandler`).
//!
//! Spawns any external ACP-compliant coding harness (`agy`, `pi`, `opencode`, `codex`, `claude`,
//! `gemini`, `dive`, or any arbitrary custom executable) over stdio JSON-RPC 2.0 NDJSON, or
//! connects over an arbitrary async stream for testing.

use crate::{AcpError, ProtocolVersion};
use crate::schema::{self as acp, AGENT_METHOD_NAMES, CLIENT_METHOD_NAMES, RequestId};
use crate::translate::extract_models_from_config_options;
use crate::transport::{IncomingMessage, JsonRpcPeer, spawn_ndjson_transport};
use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::debug;

const MAX_STDERR_LINES: usize = 64;

/// Launch specification for spawning an external ACP harness subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAgentSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
}

impl AcpAgentSpec {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        }
    }

    pub fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

/// Client-side handler for reverse Agent→Client requests (`session/request_permission`, `fs/*`,
/// `terminal/*`).
#[async_trait]
pub trait AcpClientHandler: Send + Sync + 'static {
    /// Advertised client capabilities sent in `initialize`.
    fn client_capabilities(&self) -> acp::ClientCapabilities {
        acp::ClientCapabilities::new()
    }

    async fn request_permission(
        &self,
        req: acp::RequestPermissionRequest,
    ) -> Result<acp::RequestPermissionResponse, acp::Error> {
        // Default safe policy: choose the first allow_once / allow_always option if present,
        // otherwise cancel. Implementations backed by Dive SandboxPolicy override this.
        if let Some(opt) = req.options.iter().find(|o| {
            matches!(
                o.kind,
                acp::PermissionOptionKind::AllowOnce | acp::PermissionOptionKind::AllowAlways
            )
        }) {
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
        _req: acp::ReadTextFileRequest,
    ) -> Result<acp::ReadTextFileResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    async fn write_text_file(
        &self,
        _req: acp::WriteTextFileRequest,
    ) -> Result<acp::WriteTextFileResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    async fn create_terminal(
        &self,
        _req: acp::CreateTerminalRequest,
    ) -> Result<acp::CreateTerminalResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    async fn terminal_output(
        &self,
        _req: acp::TerminalOutputRequest,
    ) -> Result<acp::TerminalOutputResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    async fn wait_for_terminal_exit(
        &self,
        _req: acp::WaitForTerminalExitRequest,
    ) -> Result<acp::WaitForTerminalExitResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    async fn kill_terminal(
        &self,
        _req: acp::KillTerminalRequest,
    ) -> Result<acp::KillTerminalResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    async fn release_terminal(
        &self,
        _req: acp::ReleaseTerminalRequest,
    ) -> Result<acp::ReleaseTerminalResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }
}

/// Minimal default client handler (auto-selects allow_once on permissions, advertises no fs/terminal).
pub struct NoopAcpClientHandler;

#[async_trait]
impl AcpClientHandler for NoopAcpClientHandler {}

/// Result of probing an external ACP agent (`initialize` + `session/new`).
#[derive(Debug, Clone)]
pub struct AcpProbeResult {
    pub protocol_version: ProtocolVersion,
    pub agent_info: Option<acp::Implementation>,
    pub agent_capabilities: acp::AgentCapabilities,
    pub session_id: Option<acp::SessionId>,
    pub modes: Option<acp::SessionModeState>,
    pub config_options: Vec<acp::SessionConfigOption>,
    pub models: Vec<String>,
}

/// Outcome of a completed `session/prompt` turn.
#[derive(Debug, Clone)]
pub struct AcpPromptOutcome {
    pub stop_reason: acp::StopReason,
}

type SessionSubscriberMap =
    Arc<Mutex<HashMap<String, mpsc::UnboundedSender<acp::SessionUpdate>>>>;

/// Active ACP v1 client connection to a subprocess or async stream.
pub struct AcpClient {
    peer: JsonRpcPeer,
    handler: Arc<dyn AcpClientHandler>,
    subscribers: SessionSubscriberMap,
    child: tokio::sync::Mutex<Option<Child>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    reader_handle: tokio::task::JoinHandle<()>,
    writer_handle: tokio::task::JoinHandle<()>,
    dispatch_handle: tokio::task::JoinHandle<()>,
    stderr_handle: Option<tokio::task::JoinHandle<()>>,
    init_info: tokio::sync::RwLock<Option<acp::InitializeResponse>>,
}

impl AcpClient {
    /// Spawn an external ACP agent subprocess and establish a bidirectional ACP v1 connection.
    pub async fn spawn(
        spec: &AcpAgentSpec,
        handler: Arc<dyn AcpClientHandler>,
    ) -> Result<Self, AcpError> {
        let mut cmd = Command::new(&spec.command);
        cmd.args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|e| {
            AcpError::Io(std::io::Error::new(
                e.kind(),
                format!("failed to spawn ACP agent `{}`: {e}", spec.command),
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Protocol("child stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Protocol("child stdout unavailable".into()))?;
        let stderr = child.stderr.take();

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
        let stderr_handle = stderr.map(|err_pipe| {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err_pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut guard) = tail.lock() {
                        if guard.len() >= MAX_STDERR_LINES {
                            guard.pop_front();
                        }
                        guard.push_back(line);
                    }
                }
            })
        });

        Ok(Self::from_io(
            stdout,
            stdin,
            handler,
            Some(child),
            stderr_tail,
            stderr_handle,
        ))
    }

    /// Connect to an ACP agent over an arbitrary async stream pair (e.g. `tokio::io::duplex`).
    pub fn connect_io<R, W>(reader: R, writer: W, handler: Arc<dyn AcpClientHandler>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_io(
            reader,
            writer,
            handler,
            None,
            Arc::new(Mutex::new(VecDeque::new())),
            None,
        )
    }

    fn from_io<R, W>(
        reader: R,
        writer: W,
        handler: Arc<dyn AcpClientHandler>,
        child: Option<Child>,
        stderr_tail: Arc<Mutex<VecDeque<String>>>,
        stderr_handle: Option<tokio::task::JoinHandle<()>>,
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (peer, mut in_rx, reader_handle, writer_handle) =
            spawn_ndjson_transport(reader, writer);
        let subscribers: SessionSubscriberMap = Arc::new(Mutex::new(HashMap::new()));

        let peer_disp = peer.clone();
        let handler_disp = handler.clone();
        let subs_disp = subscribers.clone();
        let dispatch_handle = tokio::spawn(async move {
            while let Some(msg) = in_rx.recv().await {
                match msg {
                    IncomingMessage::Request { id, method, params } => {
                        let peer_r = peer_disp.clone();
                        let handler_r = handler_disp.clone();
                        tokio::spawn(async move {
                            dispatch_agent_request(handler_r, peer_r, id, method, params).await;
                        });
                    }
                    IncomingMessage::Notification { method, params } => {
                        if method == CLIENT_METHOD_NAMES.session_update
                            && let Ok(notif) = parse_params::<acp::SessionNotification>(params)
                        {
                            let sid = notif.session_id.0.as_ref();
                            let tx_opt = subs_disp
                                .lock()
                                .ok()
                                .and_then(|m| m.get(sid).cloned());
                            if let Some(tx) = tx_opt {
                                let _ = tx.send(notif.update);
                            }
                        } else {
                            debug!(%method, "ignoring ACP agent notification");
                        }
                    }
                    IncomingMessage::Response { .. } => {}
                }
            }
        });

        Self {
            peer,
            handler,
            subscribers,
            child: tokio::sync::Mutex::new(child),
            stderr_tail,
            reader_handle,
            writer_handle,
            dispatch_handle,
            stderr_handle,
            init_info: tokio::sync::RwLock::new(None),
        }
    }

    /// Return recent stderr lines captured from the child process (useful for diagnostics).
    pub fn stderr_summary(&self) -> String {
        self.stderr_tail
            .lock()
            .ok()
            .map(|q| q.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }

    /// Returns true if the underlying transport tasks are still alive.
    pub fn is_alive(&self) -> bool {
        !self.reader_handle.is_finished() && !self.writer_handle.is_finished()
    }

    async fn enrich_error(&self, err: AcpError) -> AcpError {
        let exit_note = {
            let mut guard = self.child.lock().await;
            guard
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
                .map(|status| format!("process exited: {status}"))
        };
        let stderr = self.stderr_summary();
        let trimmed = stderr.trim();
        match err {
            AcpError::Closed(mut msg) => {
                if let Some(note) = exit_note {
                    msg.push_str(&format!(" ({note})"));
                }
                if !trimmed.is_empty() {
                    msg.push_str(&format!("\nstderr:\n{trimmed}"));
                }
                AcpError::Closed(msg)
            }
            other => other,
        }
    }

    /// Perform the ACP v1 `initialize` handshake.
    pub async fn initialize(&self) -> Result<acp::InitializeResponse, AcpError> {
        let req = acp::InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(self.handler.client_capabilities())
            .client_info(
                acp::Implementation::new("dive", env!("CARGO_PKG_VERSION")).title("Dive Harness"),
            );
        let resp: acp::InitializeResponse = match self
            .peer
            .request(AGENT_METHOD_NAMES.initialize, &req)
            .await
        {
            Ok(v) => v,
            Err(e) => return Err(self.enrich_error(e).await),
        };
        *self.init_info.write().await = Some(resp.clone());
        Ok(resp)
    }

    /// Cached `InitializeResponse` from the handshake, if completed.
    pub async fn init_info(&self) -> Option<acp::InitializeResponse> {
        self.init_info.read().await.clone()
    }

    /// Create a new ACP session (`session/new`) bound to `cwd`.
    pub async fn new_session(
        &self,
        cwd: impl Into<PathBuf>,
    ) -> Result<acp::NewSessionResponse, AcpError> {
        let req = acp::NewSessionRequest::new(cwd);
        match self.peer.request(AGENT_METHOD_NAMES.session_new, &req).await {
            Ok(v) => Ok(v),
            Err(e) => Err(self.enrich_error(e).await),
        }
    }

    /// Load an existing ACP session (`session/load`).
    pub async fn load_session(
        &self,
        session_id: impl Into<acp::SessionId>,
        cwd: impl Into<PathBuf>,
    ) -> Result<acp::LoadSessionResponse, AcpError> {
        let req = acp::LoadSessionRequest::new(session_id, cwd);
        match self.peer.request(AGENT_METHOD_NAMES.session_load, &req).await {
            Ok(v) => Ok(v),
            Err(e) => Err(self.enrich_error(e).await),
        }
    }

    /// Resume an existing ACP session (`session/resume`).
    pub async fn resume_session(
        &self,
        session_id: impl Into<acp::SessionId>,
        cwd: impl Into<PathBuf>,
    ) -> Result<acp::ResumeSessionResponse, AcpError> {
        let req = acp::ResumeSessionRequest::new(session_id, cwd);
        match self.peer.request(AGENT_METHOD_NAMES.session_resume, &req).await {
            Ok(v) => Ok(v),
            Err(e) => Err(self.enrich_error(e).await),
        }
    }

    /// List sessions (`session/list`).
    pub async fn list_sessions(
        &self,
        cwd: Option<PathBuf>,
    ) -> Result<acp::ListSessionsResponse, AcpError> {
        let mut req = acp::ListSessionsRequest::new();
        if let Some(dir) = cwd {
            req = req.cwd(dir);
        }
        match self.peer.request(AGENT_METHOD_NAMES.session_list, &req).await {
            Ok(v) => Ok(v),
            Err(e) => Err(self.enrich_error(e).await),
        }
    }

    /// Switch session mode (`session/set_mode`).
    pub async fn set_mode(
        &self,
        session_id: impl Into<acp::SessionId>,
        mode_id: impl Into<acp::SessionModeId>,
    ) -> Result<acp::SetSessionModeResponse, AcpError> {
        let req = acp::SetSessionModeRequest::new(session_id, mode_id);
        match self.peer.request(AGENT_METHOD_NAMES.session_set_mode, &req).await {
            Ok(v) => Ok(v),
            Err(e) => Err(self.enrich_error(e).await),
        }
    }

    /// Set a session configuration option (`session/set_config_option`).
    pub async fn set_config_option(
        &self,
        session_id: impl Into<acp::SessionId>,
        config_id: impl Into<acp::SessionConfigId>,
        value: impl Into<acp::SessionConfigOptionValue>,
    ) -> Result<acp::SetSessionConfigOptionResponse, AcpError> {
        let req = acp::SetSessionConfigOptionRequest::new(session_id, config_id, value);
        match self
            .peer
            .request(AGENT_METHOD_NAMES.session_set_config_option, &req)
            .await
        {
            Ok(v) => Ok(v),
            Err(e) => Err(self.enrich_error(e).await),
        }
    }

    /// Send a cooperative `session/cancel` notification for an active turn.
    pub fn cancel(&self, session_id: impl Into<acp::SessionId>) -> Result<(), AcpError> {
        let notif = acp::CancelNotification::new(session_id);
        self.peer.notify(AGENT_METHOD_NAMES.session_cancel, &notif)
    }

    /// Execute a `session/prompt` turn while streaming every incoming `session/update` to `on_update`.
    pub async fn prompt_streaming<F>(
        &self,
        session_id: &acp::SessionId,
        prompt: Vec<acp::ContentBlock>,
        mut on_update: F,
    ) -> Result<AcpPromptOutcome, AcpError>
    where
        F: FnMut(acp::SessionUpdate) + Send,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<acp::SessionUpdate>();
        let sid_key = session_id.0.to_string();
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.insert(sid_key.clone(), tx);
        }

        let req = acp::PromptRequest::new(session_id.clone(), prompt);
        let peer = self.peer.clone();
        let req_fut = tokio::spawn(async move {
            peer.request::<_, acp::PromptResponse>(AGENT_METHOD_NAMES.session_prompt, &req)
                .await
        });
        tokio::pin!(req_fut);

        let result = loop {
            tokio::select! {
                biased;
                maybe_upd = rx.recv() => {
                    if let Some(upd) = maybe_upd {
                        on_update(upd);
                    }
                }
                join_res = &mut req_fut => {
                    // Drain any already-buffered session updates before returning.
                    while let Ok(upd) = rx.try_recv() {
                        on_update(upd);
                    }
                    break match join_res {
                        Ok(Ok(resp)) => Ok(AcpPromptOutcome {
                            stop_reason: resp.stop_reason,
                        }),
                        Ok(Err(err)) => Err(self.enrich_error(err).await),
                        Err(join_err) => Err(AcpError::Protocol(format!(
                            "prompt task failed: {join_err}"
                        ))),
                    };
                }
            }
        };

        if let Ok(mut subs) = self.subscribers.lock() {
            subs.remove(&sid_key);
        }
        result
    }

    /// Probe an external ACP harness (`initialize` + `session/new`) and return its metadata,
    /// capabilities, modes, config options, and discovered models.
    pub async fn probe(
        spec: &AcpAgentSpec,
        cwd: PathBuf,
        timeout: Duration,
    ) -> Result<AcpProbeResult, AcpError> {
        let client = Self::spawn(spec, Arc::new(NoopAcpClientHandler)).await?;
        let res = tokio::time::timeout(timeout, async {
            let init = client.initialize().await?;
            let (session_id, modes, config_options) = match client.new_session(cwd).await {
                Ok(sess) => (
                    Some(sess.session_id),
                    sess.modes,
                    sess.config_options.unwrap_or_default(),
                ),
                Err(err) => {
                    debug!(%err, "ACP probe session/new failed; returning initialize metadata only");
                    (None, None, Vec::new())
                }
            };
            let models = extract_models_from_config_options(&config_options);
            Ok::<_, AcpError>(AcpProbeResult {
                protocol_version: init.protocol_version,
                agent_info: init.agent_info,
                agent_capabilities: init.agent_capabilities,
                session_id,
                modes,
                config_options,
                models,
            })
        })
        .await;
        client.shutdown().await;
        match res {
            Ok(inner) => inner,
            Err(_) => Err(AcpError::Timeout(format!(
                "timed out probing `{}` after {}s",
                spec.command,
                timeout.as_secs()
            ))),
        }
    }

    /// Gracefully shut down the connection and terminate any managed child process.
    pub async fn shutdown(self) {
        self.reader_handle.abort();
        self.writer_handle.abort();
        self.dispatch_handle.abort();
        if let Some(h) = self.stderr_handle {
            h.abort();
        }
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, acp::Error> {
    let val = params.unwrap_or_else(|| Value::Object(Default::default()));
    serde_json::from_value(val)
        .map_err(|e| acp::Error::invalid_params().data(format!("invalid params: {e}")))
}

fn send_result<R: Serialize>(peer: &JsonRpcPeer, id: RequestId, res: Result<R, acp::Error>) {
    match res {
        Ok(val) => {
            let _ = peer.respond_ok(id, &val);
        }
        Err(err) => {
            let _ = peer.respond_err(id, err);
        }
    }
}

async fn dispatch_agent_request(
    handler: Arc<dyn AcpClientHandler>,
    peer: JsonRpcPeer,
    id: RequestId,
    method: String,
    params: Option<Value>,
) {
    match method.as_str() {
        m if m == CLIENT_METHOD_NAMES.session_request_permission => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.request_permission(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == CLIENT_METHOD_NAMES.fs_read_text_file => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.read_text_file(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == CLIENT_METHOD_NAMES.fs_write_text_file => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.write_text_file(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == CLIENT_METHOD_NAMES.terminal_create => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.create_terminal(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == CLIENT_METHOD_NAMES.terminal_output => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.terminal_output(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == CLIENT_METHOD_NAMES.terminal_wait_for_exit => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.wait_for_terminal_exit(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == CLIENT_METHOD_NAMES.terminal_kill => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.kill_terminal(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == CLIENT_METHOD_NAMES.terminal_release => match parse_params(params) {
            Ok(req) => send_result(&peer, id, handler.release_terminal(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        other => {
            debug!(method = other, "unknown ACP client callback method");
            let _ = peer.respond_err(id, acp::Error::method_not_found().data(other));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{AcpAgentBackend, AcpAgentServer, AcpUpdateEmitter};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    struct MockAcpBackend {
        cancelled: Arc<AtomicBool>,
        cancel_notify: Arc<Notify>,
    }

    #[async_trait]
    impl AcpAgentBackend for MockAcpBackend {
        async fn initialize(
            &self,
            req: acp::InitializeRequest,
        ) -> Result<acp::InitializeResponse, acp::Error> {
            Ok(acp::InitializeResponse::new(req.protocol_version)
                .agent_info(acp::Implementation::new("mock-agent", "0.1.0"))
                .agent_capabilities(acp::AgentCapabilities::new().load_session(true)))
        }

        async fn new_session(
            &self,
            _req: acp::NewSessionRequest,
        ) -> Result<acp::NewSessionResponse, acp::Error> {
            Ok(acp::NewSessionResponse::new("sess-1"))
        }

        async fn prompt(
            &self,
            req: acp::PromptRequest,
            emitter: AcpUpdateEmitter,
        ) -> Result<acp::PromptResponse, acp::Error> {
            let (text, _, _) = crate::translate::prompt_blocks_to_dive(&req.prompt);
            if text == "wait-for-cancel" {
                let notified = self.cancel_notify.notified();
                emitter
                    .emit(
                        req.session_id.clone(),
                        acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
                            acp::ContentBlock::Text(acp::TextContent::new("thinking...")),
                        )),
                    )
                    .ok();
                if !self.cancelled.load(Ordering::SeqCst) {
                    notified.await;
                }
                return Ok(acp::PromptResponse::new(acp::StopReason::Cancelled));
            }

            // Exercise reverse permission request during prompt turn!
            let perm = emitter
                .request_permission(&acp::RequestPermissionRequest::new(
                    req.session_id.clone(),
                    acp::ToolCallUpdate::new(
                        "call-1",
                        acp::ToolCallUpdateFields::new().title("Run check"),
                    ),
                    vec![acp::PermissionOption::new(
                        "allow_once",
                        "Allow once",
                        acp::PermissionOptionKind::AllowOnce,
                    )],
                ))
                .await
                .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
            assert!(matches!(
                perm.outcome,
                acp::RequestPermissionOutcome::Selected(_)
            ));

            emitter
                .emit(
                    req.session_id.clone(),
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(format!("echo: {text}"))),
                    )),
                )
                .ok();
            Ok(acp::PromptResponse::new(acp::StopReason::EndTurn))
        }

        async fn cancel(&self, _session_id: acp::SessionId) -> Result<(), acp::Error> {
            self.cancelled.store(true, Ordering::SeqCst);
            self.cancel_notify.notify_waiters();
            Ok(())
        }
    }

    #[tokio::test]
    async fn client_server_duplex_roundtrip_and_cancel() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (c_read, c_write) = tokio::io::split(client_io);
        let (s_read, s_write) = tokio::io::split(server_io);

        let backend = Arc::new(MockAcpBackend {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
        });
        let server_task = tokio::spawn(AcpAgentServer::new(backend.clone()).serve_io(s_read, s_write));

        let client = AcpClient::connect_io(c_read, c_write, Arc::new(NoopAcpClientHandler));
        let init = client.initialize().await.unwrap();
        assert_eq!(init.agent_info.as_ref().unwrap().name, "mock-agent");

        let sess = client.new_session("/tmp").await.unwrap();
        assert_eq!(sess.session_id.0.as_ref(), "sess-1");

        let mut received = String::new();
        let outcome = client
            .prompt_streaming(
                &sess.session_id,
                vec![acp::ContentBlock::Text(acp::TextContent::new("hello acp"))],
                |upd| {
                    if let acp::SessionUpdate::AgentMessageChunk(c) = upd
                        && let acp::ContentBlock::Text(t) = c.content
                    {
                        received.push_str(&t.text);
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome.stop_reason, acp::StopReason::EndTurn);
        assert_eq!(received, "echo: hello acp");

        // Now test concurrent cancellation while prompt is in flight!
        let sid_cancel = sess.session_id.clone();
        let cancel_client_peer = client.peer.clone();
        let cancel_trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let notif = acp::CancelNotification::new(sid_cancel);
            cancel_client_peer
                .notify(AGENT_METHOD_NAMES.session_cancel, &notif)
                .unwrap();
        });

        let mut saw_thought = false;
        let cancel_outcome = client
            .prompt_streaming(
                &sess.session_id,
                vec![acp::ContentBlock::Text(acp::TextContent::new(
                    "wait-for-cancel",
                ))],
                |upd| {
                    if matches!(upd, acp::SessionUpdate::AgentThoughtChunk(_)) {
                        saw_thought = true;
                    }
                },
            )
            .await
            .unwrap();
        cancel_trigger.await.unwrap();
        assert!(saw_thought);
        assert!(backend.cancelled.load(Ordering::SeqCst));
        assert_eq!(cancel_outcome.stop_reason, acp::StopReason::Cancelled);

        client.shutdown().await;
        server_task.await.unwrap().unwrap();
    }
}

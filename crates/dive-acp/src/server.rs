//! ACP v1 Agent Server (`AcpAgentServer` + `AcpAgentBackend`).
//!
//! Exposes any [`AcpAgentBackend`] implementation (such as Dive's core `HarnessEngine` or
//! `WhaleDaemon`) over stdio or any bidirectional async stream using JSON-RPC 2.0 NDJSON.

use crate::AcpError;
use crate::schema::{self as acp, AGENT_METHOD_NAMES, CLIENT_METHOD_NAMES, RequestId};
use crate::translate::turn_chunk_to_acp_updates;
use crate::transport::{IncomingMessage, JsonRpcPeer, spawn_ndjson_transport};
use async_trait::async_trait;
use dive_proto::TurnStreamChunk;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::debug;

/// Cloneable handle passed to [`AcpAgentBackend`] methods to stream `session/update`
/// notifications (and optionally issue reverse client requests) back to the connected ACP Client.
#[derive(Clone)]
pub struct AcpUpdateEmitter {
    peer: JsonRpcPeer,
}

impl AcpUpdateEmitter {
    pub(crate) fn new(peer: JsonRpcPeer) -> Self {
        Self { peer }
    }

    /// Emit a raw ACP `session/update` notification for `session_id`.
    pub fn emit(
        &self,
        session_id: impl Into<acp::SessionId>,
        update: acp::SessionUpdate,
    ) -> Result<(), AcpError> {
        let notif = acp::SessionNotification::new(session_id, update);
        self.peer.notify(CLIENT_METHOD_NAMES.session_update, &notif)
    }

    /// Translate and emit a Dive [`TurnStreamChunk`] as one or more ACP `session/update`s.
    pub fn emit_turn_chunk(
        &self,
        session_id: &acp::SessionId,
        chunk: &TurnStreamChunk,
    ) -> Result<(), AcpError> {
        for update in turn_chunk_to_acp_updates(chunk) {
            self.emit(session_id.clone(), update)?;
        }
        Ok(())
    }

    /// Request user permission from the connected ACP Client (`session/request_permission`).
    pub async fn request_permission(
        &self,
        req: &acp::RequestPermissionRequest,
    ) -> Result<acp::RequestPermissionResponse, AcpError> {
        self.peer
            .request(CLIENT_METHOD_NAMES.session_request_permission, req)
            .await
    }
}

/// Core backend trait implemented by Dive's harness/server to serve ACP v1 clients.
#[async_trait]
pub trait AcpAgentBackend: Send + Sync + 'static {
    /// Handle ACP `initialize` handshake.
    async fn initialize(
        &self,
        req: acp::InitializeRequest,
    ) -> Result<acp::InitializeResponse, acp::Error>;

    /// Handle ACP `authenticate` (default: succeeds immediately for local agents).
    async fn authenticate(
        &self,
        _req: acp::AuthenticateRequest,
    ) -> Result<acp::AuthenticateResponse, acp::Error> {
        Ok(acp::AuthenticateResponse::new())
    }

    /// Create a new ACP session (`session/new`).
    async fn new_session(
        &self,
        req: acp::NewSessionRequest,
    ) -> Result<acp::NewSessionResponse, acp::Error>;

    /// Load an existing ACP session and replay history via `emitter` (`session/load`).
    async fn load_session(
        &self,
        _req: acp::LoadSessionRequest,
        _emitter: AcpUpdateEmitter,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    /// Resume an existing ACP session without history replay (`session/resume`).
    async fn resume_session(
        &self,
        _req: acp::ResumeSessionRequest,
    ) -> Result<acp::ResumeSessionResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    /// List existing sessions (`session/list`).
    async fn list_sessions(
        &self,
        _req: acp::ListSessionsRequest,
    ) -> Result<acp::ListSessionsResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    /// Delete an existing session (`session/delete`).
    async fn delete_session(
        &self,
        _req: acp::DeleteSessionRequest,
    ) -> Result<acp::DeleteSessionResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    /// Update a session's display title (`session/set_title`).
    async fn set_session_title(
        &self,
        _req: acp::SetSessionTitleRequest,
    ) -> Result<acp::SetSessionTitleResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    /// Close an active session (`session/close`).
    async fn close_session(
        &self,
        _req: acp::CloseSessionRequest,
    ) -> Result<acp::CloseSessionResponse, acp::Error> {
        Ok(acp::CloseSessionResponse::new())
    }

    /// Switch the mode for a session (`session/set_mode`).
    async fn set_session_mode(
        &self,
        _req: acp::SetSessionModeRequest,
    ) -> Result<acp::SetSessionModeResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    /// Update a session configuration option (`session/set_config_option`).
    async fn set_session_config_option(
        &self,
        _req: acp::SetSessionConfigOptionRequest,
    ) -> Result<acp::SetSessionConfigOptionResponse, acp::Error> {
        Err(acp::Error::method_not_found())
    }

    /// Execute a prompt turn (`session/prompt`), streaming progress through `emitter`.
    async fn prompt(
        &self,
        req: acp::PromptRequest,
        emitter: AcpUpdateEmitter,
    ) -> Result<acp::PromptResponse, acp::Error>;

    /// Cooperatively cancel an active prompt turn (`session/cancel`).
    async fn cancel(&self, session_id: acp::SessionId) -> Result<(), acp::Error>;
}

/// JSON-RPC 2.0 ACP v1 server wrapping any [`AcpAgentBackend`].
pub struct AcpAgentServer<B: AcpAgentBackend> {
    backend: Arc<B>,
}

impl<B: AcpAgentBackend> AcpAgentServer<B> {
    pub fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }

    /// Serve ACP v1 over process `stdin` / `stdout`.
    /// IMPORTANT: callers MUST direct all logs/tracing to `stderr`, never `stdout`.
    pub async fn serve_stdio(self) -> Result<(), AcpError> {
        self.serve_io(tokio::io::stdin(), tokio::io::stdout()).await
    }

    /// Serve ACP v1 over arbitrary async reader/writer streams (useful for sockets, pipes, or tests).
    pub async fn serve_io<R, W>(self, reader: R, writer: W) -> Result<(), AcpError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (peer, mut in_rx, reader_handle, writer_handle) =
            spawn_ndjson_transport(reader, writer);
        let emitter = AcpUpdateEmitter::new(peer.clone());

        while let Some(msg) = in_rx.recv().await {
            match msg {
                IncomingMessage::Request { id, method, params } => {
                    let backend = self.backend.clone();
                    let peer_req = peer.clone();
                    let emitter_req = emitter.clone();
                    // Spawn each request so long-running `session/prompt` calls NEVER block
                    // concurrent `session/cancel`, `session/set_mode`, or `session/list` calls.
                    tokio::spawn(async move {
                        dispatch_request(backend, peer_req, emitter_req, id, method, params).await;
                    });
                }
                IncomingMessage::Notification { method, params } => {
                    if method == AGENT_METHOD_NAMES.session_cancel {
                        if let Ok(req) = parse_params::<acp::CancelNotification>(params) {
                            let backend = self.backend.clone();
                            tokio::spawn(async move {
                                let _ = backend.cancel(req.session_id).await;
                            });
                        }
                    } else {
                        debug!(%method, "ignoring unsupported ACP client notification");
                    }
                }
                IncomingMessage::Response { .. } => {}
            }
        }

        drop(emitter);
        drop(peer);
        let _ = reader_handle.await;
        let _ = writer_handle.await;
        Ok(())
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

async fn dispatch_request<B: AcpAgentBackend>(
    backend: Arc<B>,
    peer: JsonRpcPeer,
    emitter: AcpUpdateEmitter,
    id: RequestId,
    method: String,
    params: Option<Value>,
) {
    match method.as_str() {
        m if m == AGENT_METHOD_NAMES.initialize => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.initialize(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.authenticate => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.authenticate(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_new => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.new_session(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_load => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.load_session(req, emitter).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_resume => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.resume_session(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_list => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.list_sessions(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_delete => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.delete_session(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_set_title => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.set_session_title(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_close => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.close_session(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_set_mode => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.set_session_mode(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_set_config_option => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.set_session_config_option(req).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        m if m == AGENT_METHOD_NAMES.session_prompt => match parse_params(params) {
            Ok(req) => send_result(&peer, id, backend.prompt(req, emitter).await),
            Err(err) => {
                let _ = peer.respond_err(id, err);
            }
        },
        other => {
            debug!(method = other, "unknown ACP agent method");
            let _ = peer.respond_err(id, acp::Error::method_not_found().data(other));
        }
    }
}

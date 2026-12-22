//! Layer 1 Agent Client Protocol (ACP v1) primitives for Dive.
//!
//! Strictly obeys Dive's DAG architecture: depends ONLY on `dive-proto` (Layer 0)
//! and `agent-client-protocol-schema` (official ACP v1 wire schema).
//!
//! Provides:
//! - [`transport`]: Bidirectional JSON-RPC 2.0 NDJSON framing over stdio or any async stream.
//! - [`server`]: [`AcpAgentServer`] + [`AcpAgentBackend`] so Dive's core harness can be invoked
//!   by any external ACP host (Zed, T3 Code, OpenCode, Claude/Codex conductors, another Dive, etc.).
//! - [`client`]: [`AcpClient`] + [`AcpClientHandler`] so Dive can spawn and converse with any
//!   external ACP harness (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini`, or custom commands).
//! - [`translate`]: Bidirectional conversion between ACP v1 `ContentBlock` / `SessionUpdate` and
//!   Dive's `ImageAttachment`, `FileAttachment`, `TurnStreamChunk`, and `ThreadEvent`.

pub mod client;
pub mod server;
pub mod translate;
pub mod transport;

pub use agent_client_protocol_schema::ProtocolVersion;
pub use agent_client_protocol_schema::v1 as schema;
pub use client::{
    AcpAgentSpec, AcpClient, AcpClientHandler, AcpProbeResult, AcpPromptOutcome,
    NoopAcpClientHandler,
};
pub use server::{AcpAgentBackend, AcpAgentServer, AcpUpdateEmitter};
pub use translate::{
    AcpTurnTranslator, dive_prompt_to_acp_blocks, extract_models_from_config_options,
    prompt_blocks_to_dive, turn_chunk_to_acp_updates,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum AcpError {
    #[error("ACP I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ACP JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("ACP RPC error ({code}): {message}{}", format_rpc_data(data))]
    Rpc {
        code: i32,
        message: String,
        data: Option<serde_json::Value>,
    },
    #[error("ACP transport closed: {0}")]
    Closed(String),
    #[error("ACP protocol error: {0}")]
    Protocol(String),
    #[error("ACP request timed out: {0}")]
    Timeout(String),
}

impl From<schema::Error> for AcpError {
    fn from(err: schema::Error) -> Self {
        let code: i32 = err.code.into();
        Self::Rpc {
            code,
            message: err.message,
            data: err.data,
        }
    }
}

fn format_rpc_data(data: &Option<serde_json::Value>) -> String {
    match data {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => format!(" ({})", s.trim()),
        Some(other) => format!(" ({other})"),
    }
}

//! Bidirectional JSON-RPC 2.0 NDJSON transport for ACP v1.
//!
//! Each JSON-RPC message is serialized as a single compact JSON line terminated by `\n`.
//! Supports simultaneous in-flight requests in both directions (Client→Agent and Agent→Client),
//! concurrent notifications (such as `session/update` and `session/cancel`), and clean EOF/close
//! propagation.

use crate::AcpError;
use crate::schema::{self as acp, RequestId};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{debug, warn};

/// Incoming JSON-RPC message decoded from a single NDJSON line.
#[derive(Debug)]
pub enum IncomingMessage {
    Request {
        id: RequestId,
        method: String,
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Response {
        id: RequestId,
        result: Result<Value, acp::Error>,
    },
}

type PendingRequests = Arc<Mutex<HashMap<RequestId, oneshot::Sender<Result<Value, AcpError>>>>>;

/// Cloneable handle for sending JSON-RPC 2.0 requests, responses, and notifications over
/// an established bidirectional NDJSON transport.
#[derive(Clone)]
pub struct JsonRpcPeer {
    tx: mpsc::UnboundedSender<String>,
    pending: PendingRequests,
    next_id: Arc<AtomicI64>,
}

impl JsonRpcPeer {
    /// Send a JSON-RPC request and await the remote side's response.
    pub async fn request<P, R>(&self, method: &str, params: &P) -> Result<R, AcpError>
    where
        P: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let params_val = serde_json::to_value(params)?;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params_val,
        }))?;

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().await;
            guard.insert(id.clone(), resp_tx);
        }

        if self.tx.send(line).is_err() {
            let mut guard = self.pending.lock().await;
            guard.remove(&id);
            return Err(AcpError::Closed(format!(
                "transport closed before sending `{method}`"
            )));
        }

        let raw = resp_rx.await.map_err(|_| {
            AcpError::Closed(format!(
                "transport closed while waiting for response to `{method}`"
            ))
        })??;

        // ACP responses whose schema is `default_on_null!` may return `null` on the wire.
        let parsed: R = serde_json::from_value(raw)?;
        Ok(parsed)
    }

    /// Send a one-way JSON-RPC notification (no `id`, no response expected).
    pub fn notify<P>(&self, method: &str, params: &P) -> Result<(), AcpError>
    where
        P: Serialize + ?Sized,
    {
        let params_val = serde_json::to_value(params)?;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params_val,
        }))?;
        self.tx
            .send(line)
            .map_err(|_| AcpError::Closed(format!("transport closed sending `{method}`")))
    }

    /// Send a JSON-RPC success response for an incoming request `id`.
    pub fn respond_ok<R>(&self, id: RequestId, result: &R) -> Result<(), AcpError>
    where
        R: Serialize + ?Sized,
    {
        let result_val = serde_json::to_value(result)?;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result_val,
        }))?;
        self.tx
            .send(line)
            .map_err(|_| AcpError::Closed("transport closed sending response".into()))
    }

    /// Send a JSON-RPC error response for an incoming request `id`.
    pub fn respond_err(&self, id: RequestId, error: acp::Error) -> Result<(), AcpError> {
        let err_val = serde_json::to_value(&error)?;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": err_val,
        }))?;
        self.tx
            .send(line)
            .map_err(|_| AcpError::Closed("transport closed sending error response".into()))
    }

    /// Fail all pending outbound requests (called when the reader reaches EOF or errors).
    async fn fail_all_pending(&self, reason: &str) {
        let mut guard = self.pending.lock().await;
        for (_, tx) in guard.drain() {
            let _ = tx.send(Err(AcpError::Closed(reason.to_string())));
        }
    }
}

/// Parse a raw JSON-RPC 2.0 line into an [`IncomingMessage`].
pub fn parse_jsonrpc_line(line: &str) -> Result<IncomingMessage, acp::Error> {
    let val: Value = serde_json::from_str(line).map_err(|e| {
        acp::Error::parse_error().data(format!("invalid JSON: {e}"))
    })?;
    let Some(obj) = val.as_object() else {
        return Err(acp::Error::invalid_request().data("expected JSON object"));
    };

    if let Some(method_val) = obj.get("method") {
        let Some(method) = method_val.as_str() else {
            return Err(acp::Error::invalid_request().data("`method` must be a string"));
        };
        let params = obj.get("params").cloned().filter(|v| !v.is_null());
        if let Some(id_val) = obj.get("id") {
            let id: RequestId = serde_json::from_value(id_val.clone()).map_err(|e| {
                acp::Error::invalid_request().data(format!("invalid request id: {e}"))
            })?;
            Ok(IncomingMessage::Request {
                id,
                method: method.to_string(),
                params,
            })
        } else {
            Ok(IncomingMessage::Notification {
                method: method.to_string(),
                params,
            })
        }
    } else if let Some(id_val) = obj.get("id") {
        let id: RequestId = serde_json::from_value(id_val.clone()).map_err(|e| {
            acp::Error::invalid_request().data(format!("invalid response id: {e}"))
        })?;
        if let Some(err_val) = obj.get("error")
            && !err_val.is_null()
        {
            let err: acp::Error = serde_json::from_value(err_val.clone()).unwrap_or_else(|_| {
                acp::Error::internal_error().data(err_val.clone())
            });
            Ok(IncomingMessage::Response {
                id,
                result: Err(err),
            })
        } else {
            let result = obj.get("result").cloned().unwrap_or(Value::Null);
            Ok(IncomingMessage::Response {
                id,
                result: Ok(result),
            })
        }
    } else {
        Err(acp::Error::invalid_request().data("message has neither `method` nor `id`"))
    }
}

/// Spawn the writer task and return a [`JsonRpcPeer`] alongside the receiver of inbound
/// requests/notifications and join handles for the I/O tasks.
pub fn spawn_ndjson_transport<R, W>(
    reader: R,
    mut writer: W,
) -> (
    JsonRpcPeer,
    mpsc::UnboundedReceiver<IncomingMessage>,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<IncomingMessage>();
    let pending: PendingRequests = Arc::new(Mutex::new(HashMap::new()));

    let peer = JsonRpcPeer {
        tx: out_tx,
        pending: pending.clone(),
        next_id: Arc::new(AtomicI64::new(1)),
    };

    let writer_handle = tokio::spawn(async move {
        while let Some(mut line) = out_rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if let Err(err) = writer.write_all(line.as_bytes()).await {
                debug!(%err, "ACP NDJSON writer closed");
                break;
            }
            if let Err(err) = writer.flush().await {
                debug!(%err, "ACP NDJSON flush error");
                break;
            }
        }
    });

    let peer_reader = peer.clone();
    let reader_handle = tokio::spawn(async move {
        let mut buf_reader = BufReader::new(reader);
        read_ndjson_loop(&mut buf_reader, &peer_reader, &in_tx).await;
        peer_reader.fail_all_pending("ACP stream closed").await;
    });

    (peer, in_rx, reader_handle, writer_handle)
}

async fn read_ndjson_loop<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    peer: &JsonRpcPeer,
    in_tx: &mpsc::UnboundedSender<IncomingMessage>,
) {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_jsonrpc_line(trimmed) {
                    Ok(IncomingMessage::Response { id, result }) => {
                        let waiter = {
                            let mut guard = peer.pending.lock().await;
                            guard.remove(&id)
                        };
                        if let Some(tx) = waiter {
                            let _ = tx.send(result.map_err(AcpError::from));
                        } else {
                            debug!(?id, "ignoring ACP JSON-RPC response for unknown id");
                        }
                    }
                    Ok(msg) => {
                        if in_tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        warn!(%err.message, "ignoring malformed ACP JSON-RPC line");
                    }
                }
            }
            Err(err) => {
                debug!(%err, "ACP NDJSON reader terminated with error");
                break;
            }
        }
    }
}

use crate::WhaleDaemon;
use dive_net::WhaleNetwork;
use dive_proto::{LocalIpcRequest, LocalIpcResponse, RpcError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// Start a local Unix domain socket JSON-lines IPC server for `dive-cli` and `dive-ui`.
pub fn spawn_ipc_server(
    socket_path: PathBuf,
    daemon: Arc<WhaleDaemon>,
    network: Option<Arc<WhaleNetwork>>,
) -> std::io::Result<JoinHandle<()>> {
    spawn_ipc_server_with_shared_network(socket_path, daemon, Arc::new(RwLock::new(network)))
}

/// Start local IPC immediately while the P2P `WhaleNetwork` binds asynchronously in the background.
pub fn spawn_ipc_server_with_shared_network(
    socket_path: PathBuf,
    daemon: Arc<WhaleDaemon>,
    network: Arc<RwLock<Option<Arc<WhaleNetwork>>>>,
) -> std::io::Result<JoinHandle<()>> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }

    info!(socket = %socket_path.display(), "local daemon IPC listening");

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let daemon = daemon.clone();
            let network = network.clone();
            tokio::spawn(async move {
                if let Err(err) = handle_ipc_conn(stream, daemon, network).await {
                    warn!(%err, "local IPC client connection error");
                }
            });
        }
    });
    Ok(handle)
}

async fn handle_ipc_conn(
    stream: UnixStream,
    daemon: Arc<WhaleDaemon>,
    network: Arc<RwLock<Option<Arc<WhaleNetwork>>>>,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<LocalIpcRequest>(&line) {
            Ok(LocalIpcRequest::SendPromptStream {
                thread_id,
                prompt,
                images,
                files,
            }) => {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let cancel = dive_harness::CancelSignal::new();
                let cancel_runner = cancel.clone();
                let daemon_clone = daemon.clone();
                let runner = tokio::spawn(async move {
                    let final_frame = match daemon_clone
                        .run_local_prompt_streaming(
                            thread_id,
                            prompt,
                            images,
                            files,
                            tx.clone(),
                            Some(cancel_runner),
                        )
                        .await
                    {
                        Ok(answer) => LocalIpcResponse::TurnCompleted { thread_id, answer },
                        Err(message) => LocalIpcResponse::Error(RpcError {
                            code: "HARNESS_ERROR".into(),
                            message,
                        }),
                    };
                    let _ = tx.send(final_frame);
                });

                loop {
                    tokio::select! {
                        biased;
                        eof = lines.next_line() => {
                            // Client closed the socket (e.g. user pressed Stop) -> cancel server turn immediately.
                            if matches!(eof, Ok(None) | Err(_)) {
                                cancel.cancel();
                                break;
                            }
                        }
                        frame = rx.recv() => {
                            let Some(frame) = frame else { break };
                            if write_ipc_frame(&mut writer, &frame).await.is_err() {
                                cancel.cancel();
                                break;
                            }
                        }
                    }
                }
                let _ = runner.await;
            }
            Ok(req) => {
                let net_opt = network.read().ok().and_then(|g| g.clone());
                let resp = daemon.handle_local_ipc(net_opt.as_deref(), req).await;
                write_ipc_frame(&mut writer, &resp).await?;
            }
            Err(e) => {
                let resp = LocalIpcResponse::Error(RpcError {
                    code: "BAD_IPC_REQUEST".into(),
                    message: e.to_string(),
                });
                write_ipc_frame(&mut writer, &resp).await?;
            }
        }
    }
    Ok(())
}

async fn write_ipc_frame<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    resp: &LocalIpcResponse,
) -> std::io::Result<()> {
    let mut encoded = serde_json::to_string(resp).unwrap_or_else(|e| {
        serde_json::to_string(&LocalIpcResponse::Error(RpcError {
            code: "ENCODE".into(),
            message: e.to_string(),
        }))
        .unwrap()
    });
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await
}

/// Send a single `LocalIpcRequest` to a running local `dive-server` daemon over Unix socket.
pub async fn call_local_ipc(
    socket_path: &Path,
    request: &LocalIpcRequest,
) -> Result<LocalIpcResponse, std::io::Error> {
    let stream = UnixStream::connect(socket_path).await?;
    let (reader, mut writer) = stream.into_split();
    let mut payload = serde_json::to_string(request)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    payload.push('\n');
    writer.write_all(payload.as_bytes()).await?;
    writer.flush().await?;

    let mut lines = BufReader::new(reader).lines();
    let line = lines
        .next_line()
        .await?
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "empty IPC reply"))?;
    serde_json::from_str(&line).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Send a streaming `LocalIpcRequest` (e.g. `SendPromptStream`) and receive live `StreamChunk`
/// frames until the terminal `TurnCompleted` or `Error` frame arrives.
pub async fn call_local_ipc_stream<F>(
    socket_path: &Path,
    request: &LocalIpcRequest,
    mut on_chunk: F,
) -> Result<LocalIpcResponse, std::io::Error>
where
    F: FnMut(LocalIpcResponse),
{
    let stream = UnixStream::connect(socket_path).await?;
    let (reader, mut writer) = stream.into_split();
    let mut payload = serde_json::to_string(request)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    payload.push('\n');
    writer.write_all(payload.as_bytes()).await?;
    writer.flush().await?;

    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let frame: LocalIpcResponse = serde_json::from_str(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        match frame {
            LocalIpcResponse::StreamChunk { .. } => on_chunk(frame),
            terminal => return Ok(terminal),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "IPC stream ended before completion",
    ))
}

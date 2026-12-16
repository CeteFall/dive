use dive_proto::{LocalIpcRequest, LocalIpcResponse};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum StreamCallOutcome {
    Completed(LocalIpcResponse),
    Cancelled,
}

/// Thin, Layer-4 IPC client communicating strictly via `dive-proto` over the local Unix socket.
#[derive(Debug, Clone)]
pub struct IpcClient {
    data_dir: PathBuf,
    socket_path: PathBuf,
}

impl IpcClient {
    pub fn new(data_dir: PathBuf) -> Self {
        let socket_path = data_dir.join("dive.sock");
        Self {
            data_dir,
            socket_path,
        }
    }

    pub fn is_socket_ready(&self) -> bool {
        UnixStream::connect(&self.socket_path).is_ok()
    }

    pub fn call(&self, request: &LocalIpcRequest) -> Result<LocalIpcResponse, String> {
        let mut results = self.call_batch(std::slice::from_ref(request))?;
        results
            .pop()
            .ok_or_else(|| "empty response from daemon".into())
    }

    /// Execute multiple `LocalIpcRequest`s over a single persistent Unix socket connection.
    pub fn call_batch(
        &self,
        requests: &[LocalIpcRequest],
    ) -> Result<Vec<LocalIpcResponse>, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("Daemon offline ({}): {e}", self.socket_path.display()))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut payload = String::new();
        for req in requests {
            let line = serde_json::to_string(req).map_err(|e| format!("serialize error: {e}"))?;
            payload.push_str(&line);
            payload.push('\n');
        }
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| format!("write error: {e}"))?;
        stream.flush().map_err(|e| format!("flush error: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut responses = Vec::with_capacity(requests.len());
        for _ in 0..requests.len() {
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .map_err(|e| format!("read error: {e}"))?;
            if line.trim().is_empty() {
                return Err("empty response from daemon".into());
            }
            let resp = serde_json::from_str(&line).map_err(|e| format!("decode error: {e}"))?;
            responses.push(resp);
        }
        Ok(responses)
    }

    /// Execute a streaming IPC request (e.g. `SendPromptStream`), invoking `on_frame` for each
    /// live `LocalIpcResponse::StreamChunk` and returning the terminal response or `Cancelled`
    /// if `cancel` is signalled while streaming.
    pub fn call_streaming<F>(
        &self,
        request: &LocalIpcRequest,
        cancel: Arc<AtomicBool>,
        mut on_frame: F,
    ) -> Result<StreamCallOutcome, String>
    where
        F: FnMut(LocalIpcResponse),
    {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("Daemon offline ({}): {e}", self.socket_path.display()))?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut payload =
            serde_json::to_string(request).map_err(|e| format!("serialize error: {e}"))?;
        payload.push('\n');
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| format!("write error: {e}"))?;
        stream.flush().map_err(|e| format!("flush error: {e}"))?;

        let idle_timeout = Duration::from_secs(180);
        let mut deadline = Instant::now() + idle_timeout;
        let mut reader = BufReader::new(stream);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(StreamCallOutcome::Cancelled);
            }
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => return Err("IPC stream closed before completion".into()),
                Ok(_) => {
                    deadline = Instant::now() + idle_timeout;
                    if line.trim().is_empty() {
                        continue;
                    }
                    let frame: LocalIpcResponse =
                        serde_json::from_str(&line).map_err(|e| format!("decode error: {e}"))?;
                    match frame {
                        LocalIpcResponse::StreamChunk { .. } => on_frame(frame),
                        terminal => return Ok(StreamCallOutcome::Completed(terminal)),
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(StreamCallOutcome::Cancelled);
                    }
                    if Instant::now() >= deadline {
                        return Err("IPC stream timed out waiting for response".into());
                    }
                }
                Err(e) => return Err(format!("stream read error: {e}")),
            }
        }
    }

    /// Attempt to start a sibling `dive` daemon binary (`dive up --data-dir <dir>`) in the background.
    pub fn spawn_local_daemon(&self, whale_name: &str) -> Result<Child, String> {
        let dive_bin = find_dive_binary();
        let mut cmd = Command::new(&dive_bin);
        cmd.arg("--data-dir")
            .arg(&self.data_dir)
            .arg("up")
            .arg("--name")
            .arg(whale_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        cmd.spawn().map_err(|e| {
            format!(
                "failed to launch `{}`: {e}. Build it with `cargo build -p dive-cli`.",
                dive_bin.display()
            )
        })
    }
}

fn find_dive_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("dive");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("dive")
}

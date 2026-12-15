use dive_proto::{LocalIpcRequest, LocalIpcResponse};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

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

    pub fn call(&self, request: &LocalIpcRequest) -> Result<LocalIpcResponse, String> {
        let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            format!(
                "Daemon offline ({}): {e}",
                self.socket_path.display()
            )
        })?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut payload =
            serde_json::to_string(request).map_err(|e| format!("serialize error: {e}"))?;
        payload.push('\n');
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| format!("write error: {e}"))?;
        stream.flush().map_err(|e| format!("flush error: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("read error: {e}"))?;
        if line.trim().is_empty() {
            return Err("empty response from daemon".into());
        }
        serde_json::from_str(&line).map_err(|e| format!("decode error: {e}"))
    }

    /// Execute a streaming IPC request (e.g. `SendPromptStream`), invoking `on_frame` for each
    /// live `LocalIpcResponse::StreamChunk` and returning the terminal response.
    pub fn call_streaming<F>(
        &self,
        request: &LocalIpcRequest,
        mut on_frame: F,
    ) -> Result<LocalIpcResponse, String>
    where
        F: FnMut(LocalIpcResponse),
    {
        let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            format!(
                "Daemon offline ({}): {e}",
                self.socket_path.display()
            )
        })?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(180)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut payload =
            serde_json::to_string(request).map_err(|e| format!("serialize error: {e}"))?;
        payload.push('\n');
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| format!("write error: {e}"))?;
        stream.flush().map_err(|e| format!("flush error: {e}"))?;

        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("stream read error: {e}"))?;
            if n == 0 {
                return Err("IPC stream closed before completion".into());
            }
            if line.trim().is_empty() {
                continue;
            }
            let frame: LocalIpcResponse =
                serde_json::from_str(&line).map_err(|e| format!("decode error: {e}"))?;
            match frame {
                LocalIpcResponse::StreamChunk { .. } => on_frame(frame),
                terminal => return Ok(terminal),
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
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("dive");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from("dive")
}

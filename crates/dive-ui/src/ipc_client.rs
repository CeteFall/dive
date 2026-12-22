use dive_proto::{
    EnvironmentConfig, EnvironmentRoute, IslandEndpoint, LocalIpcRequest, LocalIpcResponse,
    RouteKind, RpcRequest, RpcResponse, WhaleId,
};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum StreamCallOutcome {
    Completed(LocalIpcResponse),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteCallError {
    Transport(String),
    Unauthorized(String),
    Protocol(String),
}

impl RouteCallError {
    pub fn message(&self) -> &str {
        match self {
            Self::Transport(m) | Self::Unauthorized(m) | Self::Protocol(m) => m,
        }
    }

    pub fn should_failover(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

impl std::fmt::Display for RouteCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteProbeResult {
    Reachable { latency_ms: u64 },
    Unreachable { error: String },
}

struct ManagedSshTunnel {
    local_port: u16,
    target: String,
    remote_port: u16,
    identity_file: Option<String>,
    child: Child,
}

impl ManagedSshTunnel {
    fn matches(&self, target: &str, remote_port: u16, identity_file: Option<&str>) -> bool {
        self.target == target
            && self.remote_port == remote_port
            && self.identity_file.as_deref() == identity_file
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for ManagedSshTunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Manages on-demand local SSH port-forwarding tunnels (`ssh -N -L ...`) for `RouteKind::SshTunnel`.
#[derive(Default)]
pub struct SshTunnelManager {
    tunnels: Mutex<HashMap<String, ManagedSshTunnel>>,
}

impl SshTunnelManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ensure an active local loopback tunnel exists for `(env_id, route_id)` and return `127.0.0.1:<port>`.
    pub fn ensure_tunnel(
        &self,
        key: &str,
        target: &str,
        remote_port: u16,
        identity_file: Option<&str>,
        connect_timeout: Duration,
    ) -> Result<String, RouteCallError> {
        // Fast path: reuse an existing live tunnel whose loopback port responds.
        {
            let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get_mut(key) {
                if existing.matches(target, remote_port, identity_file) && existing.is_alive() {
                    let addr = format!("127.0.0.1:{}", existing.local_port);
                    if TcpStream::connect_timeout(
                        &SocketAddr::from(([127, 0, 0, 1], existing.local_port)),
                        Duration::from_millis(400),
                    )
                    .is_ok()
                    {
                        return Ok(addr);
                    }
                }
                map.remove(key);
            }
        }

        // Allocate a free ephemeral loopback port.
        let local_port = {
            let probe = TcpListener::bind("127.0.0.1:0").map_err(|e| {
                RouteCallError::Transport(format!("failed to allocate local tunnel port: {e}"))
            })?;
            probe.local_addr().map_err(|e| {
                RouteCallError::Transport(format!("failed to read local tunnel port: {e}"))
            })?.port()
        };

        let mut cmd = Command::new("ssh");
        cmd.arg("-N")
            .arg("-L")
            .arg(format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}"))
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("ExitOnForwardFailure=yes")
            .arg("-o")
            .arg(format!("ConnectTimeout={}", connect_timeout.as_secs().max(2)))
            .arg("-o")
            .arg("ServerAliveInterval=15")
            .arg("-o")
            .arg("ServerAliveCountMax=3")
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new");
        if let Some(id_file) = identity_file.map(str::trim).filter(|s| !s.is_empty()) {
            let expanded = if (id_file == "~" || id_file.starts_with("~/"))
                && let Ok(home) = std::env::var("HOME")
            {
                let rest = id_file.trim_start_matches('~').trim_start_matches('/');
                if rest.is_empty() {
                    home
                } else {
                    format!("{home}/{rest}")
                }
            } else {
                id_file.to_string()
            };
            cmd.arg("-i").arg(expanded);
        }
        cmd.arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| {
            RouteCallError::Transport(format!("failed to launch `ssh` for {target}: {e}"))
        })?;

        let deadline = Instant::now() + connect_timeout.max(Duration::from_secs(4));
        let loop_addr = SocketAddr::from(([127, 0, 0, 1], local_port));
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let mut err_text = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut err_text);
                }
                let detail = err_text.trim();
                let msg = if detail.is_empty() {
                    format!("SSH tunnel to {target} exited ({status})")
                } else {
                    format!("SSH tunnel to {target} failed: {detail}")
                };
                return Err(RouteCallError::Transport(msg));
            }
            if TcpStream::connect_timeout(&loop_addr, Duration::from_millis(120)).is_ok() {
                let addr = format!("127.0.0.1:{local_port}");
                let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(
                    key.to_string(),
                    ManagedSshTunnel {
                        local_port,
                        target: target.to_string(),
                        remote_port,
                        identity_file: identity_file.map(ToString::to_string),
                        child,
                    },
                );
                return Ok(addr);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RouteCallError::Transport(format!(
                    "SSH tunnel to {target} timed out"
                )));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn close_prefix(&self, prefix: &str) {
        let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|k, _| !k.starts_with(prefix));
    }

    pub fn close_all(&self) {
        let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        map.clear();
    }
}

/// Thin, Layer-4 IPC client communicating strictly via `dive-proto` over local Unix socket,
/// authenticated remote TCP, SSH port-forwarding tunnels, or Ocean P2P (via local daemon).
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

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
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

    /// Execute multiple `LocalIpcRequest`s over a single persistent local Unix socket connection.
    pub fn call_batch(
        &self,
        requests: &[LocalIpcRequest],
    ) -> Result<Vec<LocalIpcResponse>, String> {
        call_unix_batch(&self.socket_path, requests).map_err(|e| e.to_string())
    }

    /// Probe a single route of an environment with a lightweight `Ping` and measure RTT in ms.
    pub fn probe_route(
        &self,
        env_id: &str,
        route: &EnvironmentRoute,
        auth_token: Option<&str>,
        tunnels: &SshTunnelManager,
    ) -> RouteProbeResult {
        let started = Instant::now();
        let req = [LocalIpcRequest::Ping];
        match self.call_route_batch(
            env_id,
            route,
            auth_token,
            &req,
            Duration::from_millis(2500),
            Duration::from_secs(5),
            tunnels,
        ) {
            Ok(resps) => match resps.first() {
                Some(LocalIpcResponse::Pong) => RouteProbeResult::Reachable {
                    latency_ms: started.elapsed().as_millis().max(1) as u64,
                },
                Some(LocalIpcResponse::Error(err)) => RouteProbeResult::Unreachable {
                    error: format!("{}: {}", err.code, err.message),
                },
                other => RouteProbeResult::Unreachable {
                    error: format!("unexpected ping reply: {other:?}"),
                },
            },
            Err(err) => RouteProbeResult::Unreachable {
                error: err.to_string(),
            },
        }
    }

    /// Execute a batch of `LocalIpcRequest`s against an environment, trying candidate routes
    /// in priority/failover order (pinned -> active hint -> ascending priority).
    /// Returns `(used_route_id, latency_ms, responses)` on success.
    pub fn call_env_batch(
        &self,
        env: &EnvironmentConfig,
        active_route_hint: Option<&str>,
        requests: &[LocalIpcRequest],
        tunnels: &SshTunnelManager,
    ) -> Result<(String, u64, Vec<LocalIpcResponse>), String> {
        let candidates = env.candidate_routes(active_route_hint);
        if candidates.is_empty() {
            return Err(format!(
                "No enabled routes configured for environment \"{}\".",
                env.name
            ));
        }

        let mut errors: Vec<String> = Vec::new();
        for route in candidates {
            let started = Instant::now();
            let route_connect_timeout = match route.kind {
                RouteKind::Tcp { .. } => Duration::from_millis(1200),
                _ => Duration::from_secs(4),
            };
            match self.call_route_batch(
                &env.id,
                route,
                env.auth_token.as_deref(),
                requests,
                route_connect_timeout,
                Duration::from_secs(60),
                tunnels,
            ) {
                Ok(resps) => {
                    let rtt = started.elapsed().as_millis().max(1) as u64;
                    return Ok((route.id.clone(), rtt, resps));
                }
                Err(err) => {
                    let should_failover = err.should_failover();
                    errors.push(format!("{} ({}): {}", route.label, route.kind.badge_label(), err));
                    if !should_failover {
                        break;
                    }
                }
            }
        }
        Err(errors.join(" · "))
    }

    /// Execute a single `LocalIpcRequest` against an environment with automatic multi-route failover.
    pub fn call_env(
        &self,
        env: &EnvironmentConfig,
        active_route_hint: Option<&str>,
        request: &LocalIpcRequest,
        tunnels: &SshTunnelManager,
    ) -> Result<(String, u64, LocalIpcResponse), String> {
        let (route_id, rtt, mut resps) = self.call_env_batch(
            env,
            active_route_hint,
            std::slice::from_ref(request),
            tunnels,
        )?;
        let resp = resps
            .pop()
            .ok_or_else(|| format!("empty response from {}", env.name))?;
        Ok((route_id, rtt, resp))
    }

    /// Execute a streaming `LocalIpcRequest` (e.g. `SendPromptStream`) against an environment,
    /// failing over across routes if initial connection/setup fails before streaming begins.
    pub fn call_env_streaming<F>(
        &self,
        env: &EnvironmentConfig,
        active_route_hint: Option<&str>,
        request: &LocalIpcRequest,
        cancel: Arc<AtomicBool>,
        tunnels: &SshTunnelManager,
        mut on_frame: F,
    ) -> Result<(String, StreamCallOutcome), String>
    where
        F: FnMut(LocalIpcResponse),
    {
        let candidates = env.candidate_routes(active_route_hint);
        if candidates.is_empty() {
            return Err(format!(
                "No enabled routes configured for environment \"{}\".",
                env.name
            ));
        }

        let mut errors: Vec<String> = Vec::new();
        for route in candidates {
            match self.call_route_streaming(
                &env.id,
                route,
                env.auth_token.as_deref(),
                request,
                cancel.clone(),
                tunnels,
                &mut on_frame,
            ) {
                Ok(outcome) => return Ok((route.id.clone(), outcome)),
                Err(err) => {
                    let should_failover = err.should_failover();
                    errors.push(format!("{} ({}): {}", route.label, route.kind.badge_label(), err));
                    if !should_failover || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
        }
        Err(errors.join(" · "))
    }

    #[allow(clippy::too_many_arguments)]
    fn call_route_batch(
        &self,
        env_id: &str,
        route: &EnvironmentRoute,
        auth_token: Option<&str>,
        requests: &[LocalIpcRequest],
        connect_timeout: Duration,
        read_timeout: Duration,
        tunnels: &SshTunnelManager,
    ) -> Result<Vec<LocalIpcResponse>, RouteCallError> {
        match &route.kind {
            RouteKind::LocalSocket { path } => {
                let sock = if path.trim().is_empty() {
                    self.socket_path.clone()
                } else {
                    PathBuf::from(path)
                };
                call_unix_batch(&sock, requests)
            }
            RouteKind::Tcp { address } => {
                call_tcp_batch(address, auth_token, requests, connect_timeout, read_timeout)
            }
            RouteKind::SshTunnel {
                target,
                remote_port,
                identity_file,
            } => {
                let key = format!("{env_id}::{}", route.id);
                let local_addr = tunnels.ensure_tunnel(
                    &key,
                    target,
                    *remote_port,
                    identity_file.as_deref(),
                    connect_timeout,
                )?;
                call_tcp_batch(
                    &local_addr,
                    auth_token,
                    requests,
                    connect_timeout,
                    read_timeout,
                )
            }
            RouteKind::OceanP2p { whale_id, islands } => {
                call_ocean_p2p_batch(&self.socket_path, whale_id, islands, requests)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn call_route_streaming<F>(
        &self,
        env_id: &str,
        route: &EnvironmentRoute,
        auth_token: Option<&str>,
        request: &LocalIpcRequest,
        cancel: Arc<AtomicBool>,
        tunnels: &SshTunnelManager,
        on_frame: &mut F,
    ) -> Result<StreamCallOutcome, RouteCallError>
    where
        F: FnMut(LocalIpcResponse),
    {
        match &route.kind {
            RouteKind::LocalSocket { path } => {
                let sock = if path.trim().is_empty() {
                    self.socket_path.clone()
                } else {
                    PathBuf::from(path)
                };
                call_unix_streaming(&sock, request, cancel, on_frame)
            }
            RouteKind::Tcp { address } => call_tcp_streaming(
                address,
                auth_token,
                request,
                Duration::from_secs(5),
                cancel,
                on_frame,
            ),
            RouteKind::SshTunnel {
                target,
                remote_port,
                identity_file,
            } => {
                let key = format!("{env_id}::{}", route.id);
                let local_addr = tunnels.ensure_tunnel(
                    &key,
                    target,
                    *remote_port,
                    identity_file.as_deref(),
                    Duration::from_secs(6),
                )?;
                call_tcp_streaming(
                    &local_addr,
                    auth_token,
                    request,
                    Duration::from_secs(5),
                    cancel,
                    on_frame,
                )
            }
            RouteKind::OceanP2p { whale_id, islands } => {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(StreamCallOutcome::Cancelled);
                }
                let mut resps = call_ocean_p2p_batch(
                    &self.socket_path,
                    whale_id,
                    islands,
                    std::slice::from_ref(request),
                )?;
                if cancel.load(Ordering::Relaxed) {
                    return Ok(StreamCallOutcome::Cancelled);
                }
                let resp = resps
                    .pop()
                    .ok_or_else(|| RouteCallError::Protocol("empty Ocean P2P reply".into()))?;
                Ok(StreamCallOutcome::Completed(resp))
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

fn call_unix_batch(
    socket_path: &Path,
    requests: &[LocalIpcRequest],
) -> Result<Vec<LocalIpcResponse>, RouteCallError> {
    let stream = UnixStream::connect(socket_path).map_err(|e| {
        RouteCallError::Transport(format!("Daemon offline ({}): {e}", socket_path.display()))
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    write_and_read_batch(stream, requests)
}

fn call_unix_streaming<F>(
    socket_path: &Path,
    request: &LocalIpcRequest,
    cancel: Arc<AtomicBool>,
    on_frame: F,
) -> Result<StreamCallOutcome, RouteCallError>
where
    F: FnMut(LocalIpcResponse),
{
    let stream = UnixStream::connect(socket_path).map_err(|e| {
        RouteCallError::Transport(format!("Daemon offline ({}): {e}", socket_path.display()))
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    write_and_read_stream(stream, request, cancel, on_frame)
}

fn connect_tcp_authenticated(
    address: &str,
    auth_token: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<TcpStream, RouteCallError> {
    let addrs: Vec<SocketAddr> = address
        .to_socket_addrs()
        .map_err(|e| RouteCallError::Transport(format!("cannot resolve `{address}`: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(RouteCallError::Transport(format!(
            "no socket addresses resolved for `{address}`"
        )));
    }
    let mut last_err = None;
    let mut stream_opt = None;
    for sock_addr in addrs {
        match TcpStream::connect_timeout(&sock_addr, connect_timeout) {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = stream_opt.ok_or_else(|| {
        RouteCallError::Transport(format!(
            "connect {address} failed: {}",
            last_err.map_or_else(|| "unreachable".into(), |e| e.to_string())
        ))
    })?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));

    // Perform Authenticate handshake on every remote TCP connection.
    let auth_req = LocalIpcRequest::Authenticate {
        token: auth_token.unwrap_or_default().to_string(),
    };
    let mut auth_line = serde_json::to_string(&auth_req)
        .map_err(|e| RouteCallError::Protocol(format!("serialize auth error: {e}")))?;
    auth_line.push('\n');
    stream
        .write_all(auth_line.as_bytes())
        .map_err(|e| RouteCallError::Transport(format!("auth write error: {e}")))?;
    stream
        .flush()
        .map_err(|e| RouteCallError::Transport(format!("auth flush error: {e}")))?;

    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|e| RouteCallError::Transport(format!("socket clone error: {e}")))?,
    );
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| RouteCallError::Transport(format!("auth read error: {e}")))?;
    if line.trim().is_empty() {
        return Err(RouteCallError::Transport(
            "remote server closed connection during auth".into(),
        ));
    }
    let resp: LocalIpcResponse = serde_json::from_str(&line)
        .map_err(|e| RouteCallError::Protocol(format!("auth decode error: {e}")))?;
    match resp {
        LocalIpcResponse::Ok => {}
        LocalIpcResponse::Error(err) if err.code == "UNAUTHORIZED" => {
            return Err(RouteCallError::Unauthorized(err.message));
        }
        LocalIpcResponse::Error(err) => {
            return Err(RouteCallError::Unauthorized(format!(
                "{}: {}",
                err.code, err.message
            )));
        }
        other => {
            return Err(RouteCallError::Protocol(format!(
                "unexpected auth response: {other:?}"
            )));
        }
    }

    let _ = stream.set_read_timeout(Some(read_timeout));
    Ok(stream)
}

fn call_tcp_batch(
    address: &str,
    auth_token: Option<&str>,
    requests: &[LocalIpcRequest],
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Vec<LocalIpcResponse>, RouteCallError> {
    let stream = connect_tcp_authenticated(address, auth_token, connect_timeout, read_timeout)?;
    write_and_read_batch(stream, requests)
}

fn call_tcp_streaming<F>(
    address: &str,
    auth_token: Option<&str>,
    request: &LocalIpcRequest,
    connect_timeout: Duration,
    cancel: Arc<AtomicBool>,
    on_frame: F,
) -> Result<StreamCallOutcome, RouteCallError>
where
    F: FnMut(LocalIpcResponse),
{
    let stream = connect_tcp_authenticated(
        address,
        auth_token,
        connect_timeout,
        Duration::from_millis(200),
    )?;
    write_and_read_stream(stream, request, cancel, on_frame)
}

fn call_ocean_p2p_batch(
    local_socket_path: &Path,
    peer: &WhaleId,
    islands: &[IslandEndpoint],
    requests: &[LocalIpcRequest],
) -> Result<Vec<LocalIpcResponse>, RouteCallError> {
    let wrapped: Vec<LocalIpcRequest> = requests
        .iter()
        .map(|req| LocalIpcRequest::DialRemote {
            peer: peer.clone(),
            islands: islands.to_vec(),
            request: RpcRequest::Control {
                request: Box::new(req.clone()),
            },
        })
        .collect();
    let local_resps = call_unix_batch(local_socket_path, &wrapped)?;
    let mut out = Vec::with_capacity(local_resps.len());
    for resp in local_resps {
        match resp {
            LocalIpcResponse::RemoteResponse(RpcResponse::Control(inner)) => out.push(*inner),
            LocalIpcResponse::RemoteResponse(RpcResponse::Error(err)) => {
                if err.code == "PERMISSION_DENIED" {
                    return Err(RouteCallError::Unauthorized(err.message));
                }
                out.push(LocalIpcResponse::Error(err));
            }
            LocalIpcResponse::Error(err) if matches!(err.code.as_str(), "NET_ERROR" | "NETWORK_OFFLINE") => {
                return Err(RouteCallError::Transport(err.message));
            }
            LocalIpcResponse::Error(err) => out.push(LocalIpcResponse::Error(err)),
            other => {
                return Err(RouteCallError::Protocol(format!(
                    "unexpected Ocean P2P reply: {other:?}"
                )));
            }
        }
    }
    Ok(out)
}

fn write_and_read_batch<S: Read + Write>(
    mut stream: S,
    requests: &[LocalIpcRequest],
) -> Result<Vec<LocalIpcResponse>, RouteCallError> {
    let mut payload = String::new();
    for req in requests {
        let line = serde_json::to_string(req)
            .map_err(|e| RouteCallError::Protocol(format!("serialize error: {e}")))?;
        payload.push_str(&line);
        payload.push('\n');
    }
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| RouteCallError::Transport(format!("write error: {e}")))?;
    stream
        .flush()
        .map_err(|e| RouteCallError::Transport(format!("flush error: {e}")))?;

    let mut reader = BufReader::new(stream);
    let mut responses = Vec::with_capacity(requests.len());
    for _ in 0..requests.len() {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| RouteCallError::Transport(format!("read error: {e}")))?;
        if line.trim().is_empty() {
            return Err(RouteCallError::Transport(
                "empty response from daemon".into(),
            ));
        }
        let resp = serde_json::from_str(&line)
            .map_err(|e| RouteCallError::Protocol(format!("decode error: {e}")))?;
        responses.push(resp);
    }
    Ok(responses)
}

fn write_and_read_stream<S: Read + Write, F: FnMut(LocalIpcResponse)>(
    mut stream: S,
    request: &LocalIpcRequest,
    cancel: Arc<AtomicBool>,
    mut on_frame: F,
) -> Result<StreamCallOutcome, RouteCallError> {
    let mut payload = serde_json::to_string(request)
        .map_err(|e| RouteCallError::Protocol(format!("serialize error: {e}")))?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| RouteCallError::Transport(format!("write error: {e}")))?;
    stream
        .flush()
        .map_err(|e| RouteCallError::Transport(format!("flush error: {e}")))?;

    let mut reader = BufReader::new(stream);
    let mut received_any = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(StreamCallOutcome::Cancelled);
        }
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                let err = "IPC stream closed before completion".to_string();
                return Err(if received_any {
                    RouteCallError::Protocol(err)
                } else {
                    RouteCallError::Transport(err)
                });
            }
            Ok(_) => {
                if line.trim().is_empty() {
                    continue;
                }
                received_any = true;
                let frame: LocalIpcResponse = serde_json::from_str(&line)
                    .map_err(|e| RouteCallError::Protocol(format!("decode error: {e}")))?;
                match frame {
                    LocalIpcResponse::StreamChunk { .. } => on_frame(frame),
                    terminal => return Ok(StreamCallOutcome::Completed(terminal)),
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(StreamCallOutcome::Cancelled);
                }
            }
            Err(e) => {
                let msg = format!("stream read error: {e}");
                return Err(if received_any {
                    RouteCallError::Protocol(msg)
                } else {
                    RouteCallError::Transport(msg)
                });
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn multi_route_tcp_auth_and_failover_selects_healthy_route() {
        // Reserve a dead port by binding & dropping immediately.
        let dead_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        // Spawn a lightweight authenticated mock Dive TCP server on a live port.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = listener.local_addr().unwrap();
        let expected_token = "tok-failover-42".to_string();
        let expected_clone = expected_token.clone();

        let server = thread::spawn(move || {
            for stream_res in listener.incoming().take(3) {
                let Ok(mut stream) = stream_res else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut auth_line = String::new();
                if reader.read_line(&mut auth_line).unwrap_or(0) == 0 {
                    continue;
                }
                let ok_auth = matches!(
                    serde_json::from_str::<LocalIpcRequest>(&auth_line),
                    Ok(LocalIpcRequest::Authenticate { token }) if token == expected_clone
                );
                if !ok_auth {
                    let err = serde_json::to_string(&LocalIpcResponse::Error(
                        dive_proto::RpcError {
                            code: "UNAUTHORIZED".into(),
                            message: "bad token".into(),
                        },
                    ))
                    .unwrap();
                    let _ = stream.write_all(format!("{err}\n").as_bytes());
                    continue;
                }
                let ok_json = serde_json::to_string(&LocalIpcResponse::Ok).unwrap();
                let _ = stream.write_all(format!("{ok_json}\n").as_bytes());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) > 0 {
                    let resp = match serde_json::from_str::<LocalIpcRequest>(&req_line) {
                        Ok(LocalIpcRequest::Ping) => LocalIpcResponse::Pong,
                        _ => LocalIpcResponse::Ok,
                    };
                    let resp_json = serde_json::to_string(&resp).unwrap();
                    let _ = stream.write_all(format!("{resp_json}\n").as_bytes());
                }
            }
        });

        let client = IpcClient::new(std::env::temp_dir().join("dive-ui-test"));
        let tunnels = SshTunnelManager::new();
        let env = EnvironmentConfig {
            id: "remote-box".into(),
            name: "Remote Box".into(),
            is_local: false,
            whale_id: None,
            auth_token: Some(expected_token.clone()),
            routes: vec![
                EnvironmentRoute::tcp("lan-dead", "LAN", format!("127.0.0.1:{dead_port}"), 0),
                EnvironmentRoute::tcp("ts-live", "Tailscale", live_addr.to_string(), 1),
            ],
            preferred_route_id: None,
            auto_connect: true,
        };

        // 1. call_env automatically fails over from dead LAN route to live Tailscale route.
        let (used_route, _rtt, resp) = client
            .call_env(&env, None, &LocalIpcRequest::Ping, &tunnels)
            .unwrap();
        assert_eq!(used_route, "ts-live");
        assert_eq!(resp, LocalIpcResponse::Pong);

        // 2. probe_route distinguishes reachable vs unreachable routes.
        let dead_probe = client.probe_route(&env.id, &env.routes[0], Some(&expected_token), &tunnels);
        assert!(matches!(dead_probe, RouteProbeResult::Unreachable { .. }));
        let live_probe = client.probe_route(&env.id, &env.routes[1], Some(&expected_token), &tunnels);
        assert!(matches!(live_probe, RouteProbeResult::Reachable { .. }));

        // 3. Wrong token fails fast with auth error instead of succeeding.
        let bad_env = EnvironmentConfig {
            auth_token: Some("wrong".into()),
            ..env
        };
        let bad_res = client.call_env(&bad_env, Some("ts-live"), &LocalIpcRequest::Ping, &tunnels);
        assert!(bad_res.is_err());
        assert!(bad_res.unwrap_err().contains("bad token"));

        let _ = server.join();
    }
}

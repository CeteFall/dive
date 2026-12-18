use dive_proto::{
    DEFAULT_REMOTE_PORT, EnvironmentPairingBundle, EnvironmentRoute, normalize_tcp_address,
};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub struct SshSetupOptions {
    pub target: String,
    pub server_name: Option<String>,
    pub remote_port: u16,
    pub identity_file: Option<String>,
    pub force_reinstall: bool,
}

#[derive(Debug, Clone)]
pub struct SshSetupProgress {
    pub step: usize,
    pub total_steps: usize,
    pub message: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SshSetupResult {
    pub bundle: EnvironmentPairingBundle,
    pub ssh_route: EnvironmentRoute,
    pub remote_os: String,
    pub remote_arch: String,
    pub binary_action: String,
}

const REMOTE_PATH_EXPORT: &str =
    r#"export PATH="$HOME/.dive/bin:$HOME/.cargo/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH""#;

fn build_ssh_command(target: &str, identity_file: Option<&str>, connect_timeout_secs: u64) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg(format!("ConnectTimeout={connect_timeout_secs}"))
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new");
    if let Some(key) = identity_file.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("-i").arg(expand_local_tilde(key));
    }
    cmd.arg(target);
    cmd
}

fn expand_local_tilde(raw: &str) -> String {
    let trimmed = raw.trim();
    if (trimmed == "~" || trimmed.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME")
    {
        let rest = trimmed.trim_start_matches('~').trim_start_matches('/');
        return if rest.is_empty() {
            home
        } else {
            format!("{home}/{rest}")
        };
    }
    trimmed.to_string()
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn normalize_os(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "darwin" | "macos" => "macos".into(),
        "linux" => "linux".into(),
        other => other.to_string(),
    }
}

fn normalize_arch(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "x86_64".into(),
        "aarch64" | "arm64" => "aarch64".into(),
        other => other.to_string(),
    }
}

fn local_os_arch() -> (String, String) {
    (
        normalize_os(std::env::consts::OS),
        normalize_arch(std::env::consts::ARCH),
    )
}

fn rust_target_triple(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        _ => None,
    }
}

fn find_local_dive_workspace() -> Option<PathBuf> {
    let is_workspace = |dir: &Path| {
        dir.join("Cargo.toml").is_file() && dir.join("crates/dive-cli/Cargo.toml").is_file()
    };
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors() {
            if is_workspace(anc) {
                return Some(anc.to_path_buf());
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for anc in cwd.ancestors() {
            if is_workspace(anc) {
                return Some(anc.to_path_buf());
            }
        }
    }
    let compile_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent);
    if let Some(root) = compile_root
        && is_workspace(root)
    {
        return Some(root.to_path_buf());
    }
    None
}

fn find_matching_local_binary(remote_os: &str, remote_arch: &str) -> Option<PathBuf> {
    let (loc_os, loc_arch) = local_os_arch();
    // 1. Check user prebuilt cache `~/.dive/prebuilt/dive-<os>-<arch>`
    if let Ok(home) = std::env::var("HOME") {
        let prebuilt = PathBuf::from(home)
            .join(".dive/prebuilt")
            .join(format!("dive-{remote_os}-{remote_arch}"));
        if prebuilt.is_file() {
            return Some(prebuilt);
        }
    }
    // 2. Check cross-compiled workspace target `target/<triple>/release/dive`
    if let Some(ws) = find_local_dive_workspace()
        && let Some(triple) = rust_target_triple(remote_os, remote_arch)
    {
        let cross_rel = ws.join("target").join(triple).join("release/dive");
        if cross_rel.is_file() {
            return Some(cross_rel);
        }
        let cross_musl = ws
            .join("target")
            .join(triple.replace("-gnu", "-musl"))
            .join("release/dive");
        if cross_musl.is_file() {
            return Some(cross_musl);
        }
    }
    // 3. Same OS + Arch -> reuse sibling `dive` binary directly
    if loc_os == remote_os && loc_arch == remote_arch {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join("dive");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        if let Some(ws) = find_local_dive_workspace() {
            for rel in ["target/release/dive", "target/debug/dive"] {
                let cand = ws.join(rel);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn upload_binary_over_ssh(
    target: &str,
    identity_file: Option<&str>,
    local_bin: &Path,
) -> Result<String, String> {
    let bytes = std::fs::read(local_bin)
        .map_err(|e| format!("failed to read local binary {}: {e}", local_bin.display()))?;
    let mut cmd = build_ssh_command(target, identity_file, 15);
    cmd.arg(
        r#"sh -c 'set -e; mkdir -p "$HOME/.dive/bin"; cat > "$HOME/.dive/bin/dive.tmp"; chmod +x "$HOME/.dive/bin/dive.tmp"; mv -f "$HOME/.dive/bin/dive.tmp" "$HOME/.dive/bin/dive"; echo "$HOME/.dive/bin/dive"'"#,
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch ssh upload: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&bytes)
            .map_err(|e| format!("failed streaming binary over SSH: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("ssh upload failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("binary upload failed: {}", stderr.trim()));
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(if path.is_empty() {
        "$HOME/.dive/bin/dive".into()
    } else {
        path
    })
}

fn sync_workspace_and_build_remote<F>(
    target: &str,
    identity_file: Option<&str>,
    workspace_dir: &Path,
    on_progress: &mut F,
) -> Result<String, String>
where
    F: FnMut(SshSetupProgress),
{
    on_progress(SshSetupProgress {
        step: 2,
        total_steps: 4,
        message: "Uploading Dive source to remote (~550 KB)…".into(),
        detail: Some(workspace_dir.display().to_string()),
    });

    // Pack local workspace source (excluding target/, .git/, .dive/) with tar and stream into remote ~/.dive/src.
    let tar_out = Command::new("tar")
        .current_dir(workspace_dir)
        .args([
            "--exclude=target",
            "--exclude=.git",
            "--exclude=.dive",
            "-czf",
            "-",
            "Cargo.toml",
            "Cargo.lock",
            "crates",
        ])
        .output()
        .map_err(|e| format!("failed to package local Dive source with tar: {e}"))?;
    if !tar_out.status.success() {
        let err = String::from_utf8_lossy(&tar_out.stderr);
        return Err(format!("tar packaging failed: {}", err.trim()));
    }

    let mut upload = build_ssh_command(target, identity_file, 15);
    upload
        .arg(
            r#"sh -c 'set -e; rm -rf "$HOME/.dive/src/crates"; mkdir -p "$HOME/.dive/src" "$HOME/.dive/bin"; tar -xzf - -C "$HOME/.dive/src"'"#,
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut up_child = upload
        .spawn()
        .map_err(|e| format!("failed to stream source over SSH: {e}"))?;
    if let Some(mut stdin) = up_child.stdin.take() {
        stdin
            .write_all(&tar_out.stdout)
            .map_err(|e| format!("failed writing source archive over SSH: {e}"))?;
    }
    let up_res = up_child
        .wait_with_output()
        .map_err(|e| format!("source upload failed: {e}"))?;
    if !up_res.status.success() {
        let err = String::from_utf8_lossy(&up_res.stderr);
        return Err(format!("remote source extract failed: {}", err.trim()));
    }

    on_progress(SshSetupProgress {
        step: 2,
        total_steps: 4,
        message: "Compiling headless `dive` server on remote (first run may take 1–2 min)…".into(),
        detail: Some("cargo build --release -p dive-cli".into()),
    });

    let build_script = format!(
        r#"{REMOTE_PATH_EXPORT}
set -e
cd "$HOME/.dive/src"
cargo build --release -p dive-cli
cp -f target/release/dive "$HOME/.dive/bin/dive.tmp"
chmod +x "$HOME/.dive/bin/dive.tmp"
mv -f "$HOME/.dive/bin/dive.tmp" "$HOME/.dive/bin/dive"
echo "DIVE_BUILT_PATH=$HOME/.dive/bin/dive"
"#
    );

    let mut build_cmd = build_ssh_command(target, identity_file, 15);
    build_cmd
        .arg(format!("sh -c {}", shell_quote(&build_script)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = build_cmd
        .spawn()
        .map_err(|e| format!("failed to start remote cargo build: {e}"))?;

    // Stream cargo stderr lines live so the UI shows compilation progress.
    let mut last_lines: Vec<String> = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            last_lines.push(trimmed.to_string());
            if last_lines.len() > 8 {
                last_lines.remove(0);
            }
            if trimmed.starts_with("Compiling ")
                || trimmed.starts_with("Updating ")
                || trimmed.starts_with("Downloading ")
                || trimmed.starts_with("Finished ")
            {
                on_progress(SshSetupProgress {
                    step: 2,
                    total_steps: 4,
                    message: "Compiling headless `dive` server on remote…".into(),
                    detail: Some(trimmed.to_string()),
                });
            }
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("remote cargo build failed: {e}"))?;
    if !output.status.success() {
        let tail = last_lines.join(" | ");
        return Err(format!("Remote `cargo build -p dive-cli` failed: {tail}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let built_path = stdout
        .lines()
        .find_map(|l| l.strip_prefix("DIVE_BUILT_PATH="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("$HOME/.dive/bin/dive")
        .to_string();
    Ok(built_path)
}

/// Perform zero-touch SSH setup on a remote host:
/// 1. Probe OS/arch & check whether a compatible `dive` binary is installed.
/// 2. Deploy `dive` (reuse existing, upload matching local/prebuilt binary, or stream source + build `dive-cli`).
/// 3. Start (or reuse) remote `dive up --listen 0.0.0.0:<port>` with persisted auth token.
/// 4. Read back the multi-route `EnvironmentPairingBundle` (`LAN`, `Tailscale`, `Ocean P2P`) and pair it with the `SSH Tunnel` route.
pub fn run_ssh_auto_setup<F>(
    opts: &SshSetupOptions,
    mut on_progress: F,
) -> Result<SshSetupResult, String>
where
    F: FnMut(SshSetupProgress),
{
    let target = opts
        .target
        .trim()
        .strip_prefix("ssh://")
        .unwrap_or(opts.target.trim())
        .trim()
        .to_string();
    if target.is_empty() {
        return Err("Enter an SSH target (e.g. user@host or ~/.ssh/config alias).".into());
    }
    let port = if opts.remote_port == 0 {
        DEFAULT_REMOTE_PORT
    } else {
        opts.remote_port
    };
    let identity = opts
        .identity_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Step 1: Probe SSH connectivity and remote environment.
    on_progress(SshSetupProgress {
        step: 1,
        total_steps: 4,
        message: format!("Connecting to {target} via SSH…"),
        detail: Some("Probing OS, architecture, and existing Dive installation".into()),
    });

    let probe_script = format!(
        r#"{REMOTE_PATH_EXPORT}
echo "OS=$(uname -s | tr '[:upper:]' '[:lower:]')"
echo "ARCH=$(uname -m)"
echo "HOST=$(hostname -s 2>/dev/null || hostname)"
DIVE_PATH=$(command -v dive 2>/dev/null || true)
echo "DIVE=$DIVE_PATH"
if [ -n "$DIVE_PATH" ] && "$DIVE_PATH" up --help 2>/dev/null | grep -q -- "--remote"; then
  echo "DIVE_COMPAT=1"
else
  echo "DIVE_COMPAT=0"
fi
echo "CARGO=$(command -v cargo 2>/dev/null || true)"
"#
    );

    let probe_out = build_ssh_command(&target, identity, 10)
        .arg(format!("sh -c {}", shell_quote(&probe_script)))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run `ssh`: {e}"))?;

    if !probe_out.status.success() {
        let stderr = String::from_utf8_lossy(&probe_out.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("SSH connection to `{target}` failed ({}).", probe_out.status)
        } else {
            format!("SSH connection to `{target}` failed: {detail}")
        });
    }

    let mut remote_os = String::new();
    let mut remote_arch = String::new();
    let mut remote_host = String::new();
    let mut existing_dive = String::new();
    let mut dive_compat = false;
    let mut has_cargo = false;

    for line in String::from_utf8_lossy(&probe_out.stdout).lines() {
        if let Some(v) = line.strip_prefix("OS=") {
            remote_os = normalize_os(v);
        } else if let Some(v) = line.strip_prefix("ARCH=") {
            remote_arch = normalize_arch(v);
        } else if let Some(v) = line.strip_prefix("HOST=") {
            remote_host = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("DIVE=") {
            existing_dive = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("DIVE_COMPAT=") {
            dive_compat = v.trim() == "1";
        } else if let Some(v) = line.strip_prefix("CARGO=") {
            has_cargo = !v.trim().is_empty();
        }
    }
    if remote_os.is_empty() || remote_arch.is_empty() {
        return Err("Unable to detect remote OS/architecture over SSH.".into());
    }

    let server_name = opts
        .server_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| (!remote_host.is_empty()).then_some(remote_host.clone()))
        .unwrap_or_else(|| {
            target
                .rsplit('@')
                .next()
                .unwrap_or(&target)
                .to_string()
        });

    // Step 2: Ensure compatible `dive` binary on remote host.
    let (remote_dive_bin, binary_action) = if !opts.force_reinstall
        && dive_compat
        && !existing_dive.is_empty()
    {
        on_progress(SshSetupProgress {
            step: 2,
            total_steps: 4,
            message: format!("Found compatible `dive` on remote ({remote_os}/{remote_arch})"),
            detail: Some(existing_dive.clone()),
        });
        (existing_dive, "reused existing remote binary".to_string())
    } else if let Some(local_bin) = find_matching_local_binary(&remote_os, &remote_arch) {
        on_progress(SshSetupProgress {
            step: 2,
            total_steps: 4,
            message: format!("Uploading `dive` binary ({remote_os}/{remote_arch}) over SSH…"),
            detail: Some(local_bin.display().to_string()),
        });
        let path = upload_binary_over_ssh(&target, identity, &local_bin)?;
        (path, "uploaded local binary over SSH".to_string())
    } else if has_cargo {
        let Some(ws) = find_local_dive_workspace() else {
            return Err(format!(
                "No prebuilt `{remote_os}/{remote_arch}` binary found and local Dive source workspace is unavailable."
            ));
        };
        let path = sync_workspace_and_build_remote(&target, identity, &ws, &mut on_progress)?;
        (path, "built headless dive-cli from source".to_string())
    } else {
        return Err(format!(
            "Remote host ({remote_os}/{remote_arch}) has neither a compatible `dive` binary nor `cargo` installed. Install Rust (`curl https://sh.rustup.rs -sSf | sh`) on the remote host, or place a prebuilt binary at `~/.dive/prebuilt/dive-{remote_os}-{remote_arch}`."
        ));
    };

    // Step 3: Start (or reuse) remote `dive-server` daemon listening on `0.0.0.0:<port>`.
    on_progress(SshSetupProgress {
        step: 3,
        total_steps: 4,
        message: format!("Starting remote `dive-server` on :{port}…"),
        detail: Some(format!("{server_name} ({binary_action})")),
    });

    let force_restart_flag = if opts.force_reinstall || !dive_compat {
        "1"
    } else {
        "0"
    };
    let start_script = format!(
        r#"{REMOTE_PATH_EXPORT}
set -e
DATA_DIR="$HOME/.dive"
DIVE_BIN={dive_bin}
SERVER_NAME={server_name}
PORT={port}
FORCE_RESTART={force_restart}
mkdir -p "$DATA_DIR"

check_ready() {{
  URI=$("$DIVE_BIN" --data-dir "$DATA_DIR" remote info 2>/dev/null | grep '^dive-env://' | head -n 1 || true)
  if [ -n "$URI" ] && "$DIVE_BIN" --data-dir "$DATA_DIR" status 2>/dev/null | grep -q "Remote:"; then
    echo "$URI"
    return 0
  fi
  return 1
}}

if [ "$FORCE_RESTART" != "1" ]; then
  if READY_URI=$(check_ready); then
    echo "$READY_URI"
    exit 0
  fi
fi

if [ -f "$DATA_DIR/dive.pid" ]; then
  OLD_PID=$(cat "$DATA_DIR/dive.pid" 2>/dev/null || true)
  if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
    kill "$OLD_PID" 2>/dev/null || true
    sleep 0.5
  fi
fi

nohup "$DIVE_BIN" --data-dir "$DATA_DIR" up --name "$SERVER_NAME" --listen "0.0.0.0:$PORT" </dev/null >>"$DATA_DIR/server.log" 2>&1 &
echo $! > "$DATA_DIR/dive.pid"

for _i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  if READY_URI=$(check_ready); then
    echo "$READY_URI"
    exit 0
  fi
  sleep 0.4
done

echo "Remote dive-server did not become ready in time. Recent log:" >&2
tail -n 20 "$DATA_DIR/server.log" >&2 || true
exit 1
"#,
        dive_bin = shell_quote(&remote_dive_bin),
        server_name = shell_quote(&server_name),
        port = port,
        force_restart = force_restart_flag,
    );

    let start_out = build_ssh_command(&target, identity, 15)
        .arg(format!("sh -c {}", shell_quote(&start_script)))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to start remote dive-server: {e}"))?;

    if !start_out.status.success() {
        let stderr = String::from_utf8_lossy(&start_out.stderr);
        return Err(format!("Remote daemon startup failed: {}", stderr.trim()));
    }

    let uri_line = String::from_utf8_lossy(&start_out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("dive-env://"))
        .map(ToString::to_string)
        .ok_or_else(|| {
            "Remote dive-server started, but did not return a `dive-env://` pairing URI.".to_string()
        })?;

    on_progress(SshSetupProgress {
        step: 4,
        total_steps: 4,
        message: "Registering discovered routes & SSH tunnel…".into(),
        detail: Some(format!("{server_name} · {target} → :{port}")),
    });

    let mut bundle = EnvironmentPairingBundle::decode_uri(&uri_line)?;
    if !server_name.is_empty() {
        bundle.name = server_name;
    }

    // If the SSH target itself looks like a direct host/IP not yet in routes, include it too?
    // Keep remote-discovered LAN/Tailscale TCP routes + guaranteed SSH Tunnel + Ocean P2P.
    let ssh_route = EnvironmentRoute::ssh_tunnel(
        "ssh-tunnel",
        "SSH Tunnel",
        target.clone(),
        port,
        identity.map(ToString::to_string),
        0,
    );

    // Ensure normalized addresses on any TCP routes.
    for r in &mut bundle.routes {
        if let dive_proto::RouteKind::Tcp { address } = &mut r.kind {
            *address = normalize_tcp_address(address);
        }
    }

    Ok(SshSetupResult {
        bundle,
        ssh_route,
        remote_os,
        remote_arch,
        binary_action,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_escapes_single_quotes_and_normalizes_platform() {
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("a'b"), "'a'\"'\"'b'");
        assert_eq!(normalize_os("Darwin"), "macos");
        assert_eq!(normalize_arch("arm64"), "aarch64");
        assert_eq!(normalize_arch("amd64"), "x86_64");
    }
}

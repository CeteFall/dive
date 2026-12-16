pub mod jobs;

pub use jobs::{
    ForegroundOutcome, JobOutputSnapshot, JobRegistry, JobStatus, JobSummary, PromoteReason,
    RunOptions,
};

use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub(crate) const MAX_CAPTURED_PIPE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("path escape blocked: {requested} is outside worktree root {root}")]
    PathEscape { requested: String, root: String },
    #[error("sandbox is in read-only mode; command execution is blocked")]
    ReadOnlyBlocked,
    #[error("{}", format_timeout_error(*.duration, stdout, stderr))]
    Timeout {
        duration: Duration,
        stdout: String,
        stderr: String,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

fn format_timeout_error(duration: Duration, stdout: &str, stderr: &str) -> String {
    let mut msg = format!("command execution timed out after {duration:?}");
    if !stdout.trim().is_empty() {
        msg.push_str("\npartial stdout:\n");
        msg.push_str(stdout);
    }
    if !stderr.trim().is_empty() {
        msg.push_str("\npartial stderr:\n");
        msg.push_str(stderr);
    }
    msg
}

/// Declarative isolation policy enforced by every SandboxRunner backend.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub worktree_root: PathBuf,
    pub read_only: bool,
    pub full_access: bool,
    pub timeout: Duration,
    /// Environment variable prefixes/names that are stripped before child launch.
    pub scrub_env_prefixes: Vec<String>,
}

impl SandboxPolicy {
    pub fn read_only(worktree_root: PathBuf) -> Self {
        let mut p = Self::strict(worktree_root);
        p.read_only = true;
        p
    }

    pub fn strict(worktree_root: PathBuf) -> Self {
        Self {
            worktree_root,
            read_only: false,
            full_access: false,
            timeout: Duration::from_secs(300),
            scrub_env_prefixes: vec![
                "DEEPSEEK_API_KEY".into(),
                "OPENAI_API_KEY".into(),
                "ANTHROPIC_API_KEY".into(),
                "GITHUB_TOKEN".into(),
                "GH_TOKEN".into(),
                "AWS_".into(),
                "SSH_".into(),
                "DIVE_SECRET".into(),
            ],
        }
    }

    /// Unrestricted host access mode: allows paths outside worktree and full host environment.
    pub fn full_access(worktree_root: PathBuf) -> Self {
        Self {
            worktree_root,
            read_only: false,
            full_access: true,
            timeout: Duration::from_secs(300),
            scrub_env_prefixes: vec![],
        }
    }

    /// Resolve `candidate` and enforce worktree containment unless `full_access` is enabled.
    /// Resolves symlinks along existing ancestors so symlinks inside the worktree cannot escape.
    pub fn resolve_contained_path(&self, candidate: &Path) -> Result<PathBuf, SandboxError> {
        let root_lex = normalize_lexical(&self.worktree_root);
        let raw = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root_lex.join(candidate)
        };
        if self.full_access {
            return Ok(normalize_lexical(&raw));
        }

        let canonical_root = resolve_real_path(&root_lex);
        let resolved = resolve_real_path(&raw);

        if !resolved.starts_with(&canonical_root) {
            return Err(SandboxError::PathEscape {
                requested: candidate.display().to_string(),
                root: canonical_root.display().to_string(),
            });
        }
        Ok(resolved)
    }

    /// Filter an environment map by stripping sensitive host secrets (no-op in `full_access`).
    pub fn sanitize_env(
        &self,
        env: impl IntoIterator<Item = (String, String)>,
    ) -> BTreeMap<String, String> {
        if self.full_access {
            return env.into_iter().collect();
        }
        env.into_iter()
            .filter(|(k, _)| {
                let upper = k.to_ascii_uppercase();
                !self
                    .scrub_env_prefixes
                    .iter()
                    .any(|p| upper == *p || upper.starts_with(p))
            })
            .collect()
    }
}

fn resolve_real_path(path: &Path) -> PathBuf {
    resolve_real_path_depth(path, 0)
}

fn resolve_real_path_depth(path: &Path, depth: usize) -> PathBuf {
    if depth > 16 {
        return normalize_lexical(path);
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut cur = normalize_lexical(path);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !cur.as_os_str().is_empty() {
        if let Ok(canon) = std::fs::canonicalize(&cur) {
            let mut out = canon;
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return normalize_lexical(&out);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
            && let Ok(target) = std::fs::read_link(&cur)
        {
            let mut expanded = if target.is_absolute() {
                target
            } else {
                cur.parent().unwrap_or_else(|| Path::new("")).join(target)
            };
            for seg in tail.into_iter().rev() {
                expanded.push(seg);
            }
            return resolve_real_path_depth(&expanded, depth + 1);
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                cur.pop();
            }
            None => break,
        }
    }
    normalize_lexical(path)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub extra_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[async_trait]
pub trait SandboxRunner: Send + Sync {
    async fn run(
        &self,
        policy: &SandboxPolicy,
        spec: &CommandSpec,
    ) -> Result<CommandOutput, SandboxError>;
}

/// Baseline userspace sandbox that enforces worktree path containment, timeout,
/// and secret environment scrubbing. OS-level confinement (macOS Seatbelt / Linux bwrap+Landlock)
/// plugs into this same trait.
#[derive(Debug, Default)]
pub struct LocalProcessSandbox;

#[async_trait]
impl SandboxRunner for LocalProcessSandbox {
    async fn run(
        &self,
        policy: &SandboxPolicy,
        spec: &CommandSpec,
    ) -> Result<CommandOutput, SandboxError> {
        if policy.read_only {
            return Err(SandboxError::ReadOnlyBlocked);
        }
        let safe_cwd = policy.resolve_contained_path(&spec.cwd)?;
        let mut clean_env = policy.sanitize_env(std::env::vars());
        for (k, v) in &spec.extra_env {
            clean_env.insert(k.clone(), v.clone());
        }

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(&safe_cwd)
            .env_clear()
            .envs(&clean_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn()?;
        let mut pg_guard = ProcessGroupGuard(child.id());

        let stdout_task = child.stdout.take().map(spawn_bounded_reader);
        let stderr_task = child.stderr.take().map(spawn_bounded_reader);

        let wait_res = tokio::time::timeout(policy.timeout, child.wait()).await;
        match wait_res {
            Ok(Ok(status)) => {
                let (stdout_res, stderr_res) = tokio::join!(
                    collect_reader_bounded(stdout_task, Duration::from_millis(400)),
                    collect_reader_bounded(stderr_task, Duration::from_millis(400)),
                );
                if stdout_res.1 && stderr_res.1 {
                    pg_guard.disarm();
                } else {
                    // An orphaned grandchild (e.g. background `sleep`) inherited stdio pipes;
                    // terminate the process group so it neither hangs this call nor leaks.
                    drop(pg_guard);
                }
                Ok(CommandOutput {
                    exit_code: status.code().unwrap_or(-1),
                    stdout: stdout_res.0,
                    stderr: stderr_res.0,
                })
            }
            Ok(Err(io_err)) => {
                drop(pg_guard);
                Err(SandboxError::Io(io_err))
            }
            Err(_) => {
                // Terminate process group first so pipe writers close, then harvest partial output.
                drop(pg_guard);
                let _ = child.kill().await;
                let (stdout_res, stderr_res) = tokio::join!(
                    collect_reader_bounded(stdout_task, Duration::from_millis(400)),
                    collect_reader_bounded(stderr_task, Duration::from_millis(400)),
                );
                Err(SandboxError::Timeout {
                    duration: policy.timeout,
                    stdout: stdout_res.0,
                    stderr: stderr_res.0,
                })
            }
        }
    }
}

struct BoundedPipeReader {
    buf: Arc<Mutex<Vec<u8>>>,
    handle: tokio::task::JoinHandle<()>,
}

fn spawn_bounded_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
) -> BoundedPipeReader {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let shared = buf.clone();
    let handle = tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.len() < MAX_CAPTURED_PIPE_BYTES {
                        let take = n.min(MAX_CAPTURED_PIPE_BYTES - guard.len());
                        guard.extend_from_slice(&chunk[..take]);
                    } else if guard.len() >= MAX_CAPTURED_PIPE_BYTES {
                        // Keep draining pipe so child never blocks on a full OS pipe buffer,
                        // retaining the most recent tail if output exceeds cap.
                        let keep_tail = MAX_CAPTURED_PIPE_BYTES / 2;
                        if n >= keep_tail {
                            guard.clear();
                            guard.extend_from_slice(&chunk[n - keep_tail..n]);
                        } else {
                            let drop_n = (guard.len() + n).saturating_sub(MAX_CAPTURED_PIPE_BYTES);
                            if drop_n > 0 {
                                guard.drain(..drop_n);
                            }
                            guard.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
        }
    });
    BoundedPipeReader { buf, handle }
}

async fn collect_reader_bounded(
    task: Option<BoundedPipeReader>,
    limit: Duration,
) -> (String, bool) {
    let Some(BoundedPipeReader { buf, mut handle }) = task else {
        return (String::new(), true);
    };
    let closed = match tokio::time::timeout(limit, &mut handle).await {
        Ok(_) => true,
        Err(_) => {
            handle.abort();
            false
        }
    };
    let text = {
        let guard = buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard).into_owned()
    };
    (text, closed)
}

/// Ensures the entire spawned Unix process group is terminated if the command times out
/// or its future is dropped on turn cancellation (preventing orphan/zombie child processes).
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_parent_traversal_escape() {
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp/dive-worktrees/wt-1"));
        assert!(
            policy
                .resolve_contained_path(Path::new("src/main.rs"))
                .is_ok()
        );
        assert!(matches!(
            policy.resolve_contained_path(Path::new("../../etc/passwd")),
            Err(SandboxError::PathEscape { .. })
        ));
    }

    #[test]
    fn scrubs_api_keys_and_ssh_env() {
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp/wt"));
        let sanitized = policy.sanitize_env(vec![
            ("PATH".into(), "/usr/bin".into()),
            ("DEEPSEEK_API_KEY".into(), "sk-secret".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "aws-secret".into()),
            ("SSH_AUTH_SOCK".into(), "/tmp/agent.sock".into()),
        ]);
        assert!(sanitized.contains_key("PATH"));
        assert!(!sanitized.contains_key("DEEPSEEK_API_KEY"));
        assert!(!sanitized.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!sanitized.contains_key("SSH_AUTH_SOCK"));
    }

    #[tokio::test]
    async fn local_sandbox_executes_command_with_scrubbed_env() {
        let dir = std::env::temp_dir();
        let policy = SandboxPolicy::strict(dir.clone());
        let runner = LocalProcessSandbox;
        let out = runner
            .run(
                &policy,
                &CommandSpec {
                    program: "echo".into(),
                    args: vec!["hello-whale".into()],
                    cwd: dir,
                    extra_env: BTreeMap::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout.trim(), "hello-whale");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_preserves_partial_stdout_and_kills_process() {
        let dir = std::env::temp_dir();
        let mut policy = SandboxPolicy::strict(dir.clone());
        policy.timeout = Duration::from_millis(250);
        let runner = LocalProcessSandbox;
        let err = runner
            .run(
                &policy,
                &CommandSpec {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo partial-progress-line; sleep 10".into()],
                    cwd: dir,
                    extra_env: BTreeMap::new(),
                },
            )
            .await
            .unwrap_err();
        match err {
            SandboxError::Timeout { stdout, .. } => {
                assert!(
                    stdout.contains("partial-progress-line"),
                    "stdout={stdout:?}"
                );
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_only_blocks_commands_and_full_access_allows_external_paths() {
        let dir = std::env::temp_dir();
        let ro = SandboxPolicy::read_only(dir.clone());
        let runner = LocalProcessSandbox;
        let err = runner
            .run(
                &ro,
                &CommandSpec {
                    program: "echo".into(),
                    args: vec!["blocked".into()],
                    cwd: dir.clone(),
                    extra_env: BTreeMap::new(),
                },
            )
            .await;
        assert!(matches!(err, Err(SandboxError::ReadOnlyBlocked)));

        let full = SandboxPolicy::full_access(PathBuf::from("/tmp/dive-worktrees/wt-1"));
        assert!(full.resolve_contained_path(Path::new("/etc/hosts")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn blocks_symlink_escape_outside_worktree() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("dive-sandbox-sym-{}", std::process::id()));
        let wt = base.join("wt");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();

        // Symlink to existing outside file, outside directory, and broken outside target.
        symlink(outside.join("secret.txt"), wt.join("leak.txt")).unwrap();
        symlink(&outside, wt.join("escape_dir")).unwrap();
        symlink(outside.join("not_yet.txt"), wt.join("broken_leak.txt")).unwrap();

        let policy = SandboxPolicy::strict(wt.clone());
        assert!(matches!(
            policy.resolve_contained_path(Path::new("leak.txt")),
            Err(SandboxError::PathEscape { .. })
        ));
        assert!(matches!(
            policy.resolve_contained_path(Path::new("escape_dir/new_file.txt")),
            Err(SandboxError::PathEscape { .. })
        ));
        assert!(matches!(
            policy.resolve_contained_path(Path::new("broken_leak.txt")),
            Err(SandboxError::PathEscape { .. })
        ));
        // Normal path inside worktree still succeeds.
        assert!(
            policy
                .resolve_contained_path(Path::new("nested/ok.rs"))
                .is_ok()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_jobs_support_incremental_output_kill_and_timeout_promotion() {
        let dir = std::env::temp_dir().join(format!("dive-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let registry = JobRegistry::new();
        let mut policy = SandboxPolicy::strict(dir.clone());
        policy.timeout = Duration::from_millis(250);

        // 1. Explicit background spawn + incremental read + kill
        let spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "echo start-line; sleep 0.15; echo second-line; sleep 30".into(),
            ],
            cwd: PathBuf::from("."),
            extra_env: BTreeMap::new(),
        };
        let summary = registry
            .spawn(&policy, &spec, "bg-test".into())
            .expect("spawn bg job");
        assert_eq!(summary.status, JobStatus::Running);
        assert_eq!(registry.list().len(), 1);

        let snap1 = registry
            .read_output(&summary.id, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(snap1.stdout_delta.contains("start-line"));

        // Wait for second line
        let mut got_second = snap1.stdout_delta.contains("second-line");
        if !got_second {
            let snap2 = registry
                .read_output(&summary.id, Duration::from_secs(2))
                .await
                .unwrap();
            got_second = snap2.stdout_delta.contains("second-line");
        }
        assert!(got_second, "expected incremental second-line output");

        let killed = registry.kill(&summary.id).await.unwrap();
        assert_eq!(killed.status, JobStatus::Killed);

        // 2. Foreground command exceeding timeout auto-promotes to background job
        let slow_spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "echo boot-ok; sleep 0.45; echo finish-ok".into(),
            ],
            cwd: PathBuf::from("."),
            extra_env: BTreeMap::new(),
        };
        let outcome = registry
            .run_or_promote(&policy, &slow_spec, "slow-build".into())
            .await
            .unwrap();
        let promoted_id = match outcome {
            ForegroundOutcome::Promoted {
                job_id,
                partial_stdout,
                ..
            } => {
                assert!(partial_stdout.contains("boot-ok"));
                job_id
            }
            other => {
                panic!("expected promotion on 250ms timeout, got: {other:?}");
            }
        };

        // Wait for the promoted background job to finish naturally and read its remaining output.
        let mut saw_finish = false;
        for _ in 0..10 {
            let snap = registry
                .read_output(&promoted_id, Duration::from_millis(500))
                .await
                .unwrap();
            if snap.stdout_delta.contains("finish-ok") {
                saw_finish = true;
            }
            if matches!(snap.status, JobStatus::Exited(0)) {
                break;
            }
        }
        assert!(saw_finish, "promoted job should finish and emit finish-ok");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_sandbox_does_not_hang_on_orphaned_pipe_inheriting_sleep() {
        let dir = std::env::temp_dir().join(format!("dive-orphan-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo fast-exit; (sleep 30) &".into()],
            cwd: PathBuf::from("."),
            extra_env: BTreeMap::new(),
        };
        let started = std::time::Instant::now();
        let out = LocalProcessSandbox.run(&policy, &spec).await.unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.contains("fast-exit"));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "expected fast return despite orphaned sleep, took {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_stop_on_pattern_and_idle_timeout_avoid_dead_wait() {
        let dir = std::env::temp_dir().join(format!("dive-early-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let registry = JobRegistry::new();
        let mut policy = SandboxPolicy::strict(dir.clone());
        policy.timeout = Duration::from_secs(20);

        // 1. Pattern match with kill_on_stop: true terminates immediately instead of waiting 20s.
        let trap_spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "echo booting; echo '[trap] page fault'; sleep 20".into(),
            ],
            cwd: PathBuf::from("."),
            extra_env: BTreeMap::new(),
        };
        let started = std::time::Instant::now();
        let outcome = registry
            .run_or_promote_with_options(
                &policy,
                &trap_spec,
                "qemu-trap".into(),
                RunOptions {
                    idle_timeout: None,
                    stop_on_pattern: Some("[trap]".into()),
                    kill_on_stop: true,
                },
            )
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        match outcome {
            ForegroundOutcome::StoppedEarly { reason, stdout, .. } => {
                assert_eq!(reason, PromoteReason::PatternMatched("[trap]".into()));
                assert!(stdout.contains("[trap] page fault"));
            }
            other => panic!("expected StoppedEarly, got {other:?}"),
        }
        assert!(
            registry.list().is_empty(),
            "killed job should be cleaned up"
        );

        // 2. Idle timeout promotes early when process goes silent (like QEMU wfi).
        let wfi_spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo kernel-ready; sleep 20".into()],
            cwd: PathBuf::from("."),
            extra_env: BTreeMap::new(),
        };
        let started = std::time::Instant::now();
        let outcome = registry
            .run_or_promote_with_options(
                &policy,
                &wfi_spec,
                "qemu-idle".into(),
                RunOptions {
                    idle_timeout: Some(Duration::from_millis(300)),
                    stop_on_pattern: None,
                    kill_on_stop: false,
                },
            )
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        let job_id = match outcome {
            ForegroundOutcome::Promoted {
                job_id,
                reason,
                partial_stdout,
                ..
            } => {
                assert!(matches!(reason, PromoteReason::IdleTimeout(_)));
                assert!(partial_stdout.contains("kernel-ready"));
                job_id
            }
            other => panic!("expected Promoted on idle timeout, got {other:?}"),
        };
        let _ = registry.kill(&job_id).await.unwrap();

        // 3. Background job_output with until_pattern waits until pattern arrives.
        let bg_spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "echo init; sleep 0.15; echo listening:8080; sleep 20".into(),
            ],
            cwd: PathBuf::from("."),
            extra_env: BTreeMap::new(),
        };
        let bg = registry.spawn(&policy, &bg_spec, "server".into()).unwrap();
        let snap = registry
            .read_output_with_options(&bg.id, Duration::from_secs(5), None, Some("listening:8080"))
            .await
            .unwrap();
        assert!(snap.stdout_delta.contains("listening:8080"));
        let _ = registry.kill(&bg.id).await.unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}

use crate::{CommandOutput, CommandSpec, MAX_CAPTURED_PIPE_BYTES, SandboxError, SandboxPolicy};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Exited(i32),
    Killed,
}

impl JobStatus {
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn label(self) -> String {
        match self {
            Self::Running => "running".to_string(),
            Self::Exited(code) => format!("exited (code {code})"),
            Self::Killed => "killed".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSummary {
    pub id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub pid: Option<u32>,
    pub status: JobStatus,
    pub elapsed_secs: u64,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct JobOutputSnapshot {
    pub id: String,
    pub command: String,
    pub status: JobStatus,
    pub elapsed_secs: u64,
    pub stdout_delta: String,
    pub stderr_delta: String,
    pub total_stdout_bytes: usize,
    pub total_stderr_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromoteReason {
    Timeout,
    IdleTimeout(Duration),
    PatternMatched(String),
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Return early if no stdout/stderr bytes arrive for this duration.
    pub idle_timeout: Option<Duration>,
    /// Return early as soon as stdout or stderr contains this literal substring.
    pub stop_on_pattern: Option<String>,
    /// When `true` and an early stop (`idle_timeout` or `stop_on_pattern`) fires, kill the
    /// process group immediately instead of leaving it running as a background job.
    pub kill_on_stop: bool,
}

#[derive(Debug, Clone)]
pub enum ForegroundOutcome {
    Completed(CommandOutput),
    Promoted {
        job_id: String,
        elapsed: Duration,
        reason: PromoteReason,
        partial_stdout: String,
        partial_stderr: String,
    },
    StoppedEarly {
        elapsed: Duration,
        reason: PromoteReason,
        stdout: String,
        stderr: String,
    },
}

#[derive(Default)]
struct RollingStream {
    /// Total bytes written since job start (monotonic).
    total_written: usize,
    /// Absolute byte offset corresponding to `buf[0]`.
    base_offset: usize,
    /// Rolling buffer capped at `MAX_CAPTURED_PIPE_BYTES`.
    buf: Vec<u8>,
    /// Absolute byte offset already delivered to `job_output`.
    read_cursor: usize,
    /// Set once pipe hits EOF.
    eof: bool,
}

impl RollingStream {
    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_written += data.len();
        if data.len() >= MAX_CAPTURED_PIPE_BYTES {
            let keep = &data[data.len() - MAX_CAPTURED_PIPE_BYTES..];
            self.buf.clear();
            self.buf.extend_from_slice(keep);
            self.base_offset = self.total_written - self.buf.len();
        } else {
            self.buf.extend_from_slice(data);
            if self.buf.len() > MAX_CAPTURED_PIPE_BYTES {
                let overflow = self.buf.len() - MAX_CAPTURED_PIPE_BYTES;
                self.buf.drain(..overflow);
                self.base_offset += overflow;
            }
        }
    }

    fn has_unread(&self) -> bool {
        self.read_cursor < self.total_written
    }

    fn take_unread(&mut self) -> String {
        if self.read_cursor >= self.total_written {
            return String::new();
        }
        let start = self.read_cursor.saturating_sub(self.base_offset);
        let slice = &self.buf[start.min(self.buf.len())..];
        let mut out = String::new();
        if self.read_cursor < self.base_offset {
            let dropped = self.base_offset - self.read_cursor;
            out.push_str(&format!("[... {dropped} bytes rolled out of buffer ...]\n"));
        }
        out.push_str(&String::from_utf8_lossy(slice));
        self.read_cursor = self.total_written;
        out
    }

    fn all_retained(&self) -> String {
        String::from_utf8_lossy(&self.buf).into_owned()
    }

    fn contains_pattern(&self, pattern: &str) -> bool {
        if pattern.is_empty() {
            return false;
        }
        String::from_utf8_lossy(&self.buf).contains(pattern)
    }

    fn unread_contains_pattern(&self, pattern: &str) -> bool {
        if pattern.is_empty() || self.read_cursor >= self.total_written {
            return false;
        }
        let start = self.read_cursor.saturating_sub(self.base_offset);
        let slice = &self.buf[start.min(self.buf.len())..];
        String::from_utf8_lossy(slice).contains(pattern)
    }
}

struct JobState {
    status: JobStatus,
    stdout: RollingStream,
    stderr: RollingStream,
    last_output_at: Instant,
    notified_done: bool,
}

struct JobEntry {
    id: String,
    command: String,
    cwd: PathBuf,
    pid: Option<u32>,
    started_at: Instant,
    state: Mutex<JobState>,
    notify: Notify,
}

impl JobEntry {
    fn terminate_process_group(&self) {
        if let Some(pid) = self.pid {
            kill_process_group(pid);
        }
    }

    fn summary(&self) -> JobSummary {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        JobSummary {
            id: self.id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            pid: self.pid,
            status: st.status,
            elapsed_secs: self.started_at.elapsed().as_secs(),
            stdout_bytes: st.stdout.total_written,
            stderr_bytes: st.stderr.total_written,
        }
    }

    fn snapshot_unread(&self) -> JobOutputSnapshot {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.status.is_running() {
            st.notified_done = true;
        }
        let stdout_delta = st.stdout.take_unread();
        let stderr_delta = st.stderr.take_unread();
        JobOutputSnapshot {
            id: self.id.clone(),
            command: self.command.clone(),
            status: st.status,
            elapsed_secs: self.started_at.elapsed().as_secs(),
            stdout_delta,
            stderr_delta,
            total_stdout_bytes: st.stdout.total_written,
            total_stderr_bytes: st.stderr.total_written,
        }
    }
}

/// Manages background sandboxed shell processes with process-group cleanup, incremental output
/// streaming, and automatic foreground timeout promotion.
#[derive(Default)]
pub struct JobRegistry {
    next_id: AtomicU64,
    jobs: Mutex<BTreeMap<String, Arc<JobEntry>>>,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawn a sandboxed command in the background under `policy`.
    pub fn spawn(
        &self,
        policy: &SandboxPolicy,
        spec: &CommandSpec,
        label: String,
    ) -> Result<JobSummary, SandboxError> {
        let entry = self.spawn_entry(policy, spec, label)?;
        Ok(entry.summary())
    }

    fn spawn_entry(
        &self,
        policy: &SandboxPolicy,
        spec: &CommandSpec,
        label: String,
    ) -> Result<Arc<JobEntry>, SandboxError> {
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
        let pid = child.id();
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("job-{seq}");

        let now = Instant::now();
        let entry = Arc::new(JobEntry {
            id: id.clone(),
            command: label,
            cwd: safe_cwd,
            pid,
            started_at: now,
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                stdout: RollingStream::default(),
                stderr: RollingStream::default(),
                last_output_at: now,
                notified_done: false,
            }),
            notify: Notify::new(),
        });

        if let Some(stdout) = child.stdout.take() {
            let e = entry.clone();
            tokio::spawn(async move {
                pump_stream(stdout, e, true).await;
            });
        } else {
            entry
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stdout
                .eof = true;
        }
        if let Some(stderr) = child.stderr.take() {
            let e = entry.clone();
            tokio::spawn(async move {
                pump_stream(stderr, e, false).await;
            });
        } else {
            entry
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stderr
                .eof = true;
        }

        let waiter_entry = entry.clone();
        tokio::spawn(async move {
            let status = match child.wait().await {
                Ok(st) => JobStatus::Exited(st.code().unwrap_or(-1)),
                Err(_) => JobStatus::Exited(-1),
            };
            {
                let mut st = waiter_entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.status == JobStatus::Running {
                    st.status = status;
                }
            }
            waiter_entry.notify.notify_waiters();
        });

        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, entry.clone());
        Ok(entry)
    }

    /// Execute a command in the foreground up to `policy.timeout`. If the process finishes in time,
    /// returns `Completed` and removes it from the registry. If it is still running at timeout,
    /// automatically promotes it to a tracked background job instead of killing it.
    pub async fn run_or_promote(
        &self,
        policy: &SandboxPolicy,
        spec: &CommandSpec,
        label: String,
    ) -> Result<ForegroundOutcome, SandboxError> {
        self.run_or_promote_with_options(policy, spec, label, RunOptions::default())
            .await
    }

    /// Execute a command in the foreground with optional early-exit controls (`idle_timeout`,
    /// `stop_on_pattern`, and `kill_on_stop`).
    pub async fn run_or_promote_with_options(
        &self,
        policy: &SandboxPolicy,
        spec: &CommandSpec,
        label: String,
        options: RunOptions,
    ) -> Result<ForegroundOutcome, SandboxError> {
        let entry = self.spawn_entry(policy, spec, label)?;
        let mut cancel_guard = PendingForegroundGuard {
            entry: Some(entry.clone()),
        };

        let pattern = options
            .stop_on_pattern
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let deadline = Instant::now() + policy.timeout;
        let early_reason: Option<PromoteReason> = loop {
            let notified = entry.notify.notified();
            let now = Instant::now();
            let sleep_for = {
                let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if !st.status.is_running() {
                    break None;
                }
                if let Some(ref pat) = pattern
                    && (st.stdout.contains_pattern(pat) || st.stderr.contains_pattern(pat))
                {
                    break Some(PromoteReason::PatternMatched(pat.clone()));
                }
                let remaining = deadline.saturating_duration_since(now);
                if remaining.is_zero() {
                    break Some(PromoteReason::Timeout);
                }
                if let Some(idle) = options.idle_timeout {
                    let idle_deadline = st.last_output_at + idle;
                    let idle_rem = idle_deadline.saturating_duration_since(now);
                    if idle_rem.is_zero() {
                        break Some(PromoteReason::IdleTimeout(idle));
                    }
                    remaining.min(idle_rem)
                } else {
                    remaining
                }
            };
            let _ = tokio::time::timeout(sleep_for, notified).await;
        };

        cancel_guard.disarm();

        match early_reason {
            None => {
                wait_for_pipes_eof(&entry, Duration::from_millis(400)).await;
                let (pipes_closed, exit_code, stdout, stderr) = {
                    let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    let code = match st.status {
                        JobStatus::Exited(c) => c,
                        JobStatus::Killed => -1,
                        JobStatus::Running => -1,
                    };
                    (
                        st.stdout.eof && st.stderr.eof,
                        code,
                        st.stdout.all_retained(),
                        st.stderr.all_retained(),
                    )
                };
                if !pipes_closed {
                    // Clean up orphaned grandchildren (e.g. background `sleep`) holding stdio open.
                    entry.terminate_process_group();
                }
                self.jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&entry.id);
                Ok(ForegroundOutcome::Completed(CommandOutput {
                    exit_code,
                    stdout,
                    stderr,
                }))
            }
            Some(reason) => {
                let should_kill = options.kill_on_stop && !matches!(reason, PromoteReason::Timeout);
                if should_kill {
                    {
                        let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.status.is_running() {
                            st.status = JobStatus::Killed;
                        }
                    }
                    entry.terminate_process_group();
                    entry.notify.notify_waiters();
                    wait_for_pipes_eof(&entry, Duration::from_millis(250)).await;
                    let (stdout, stderr) = {
                        let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                        (st.stdout.all_retained(), st.stderr.all_retained())
                    };
                    self.jobs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&entry.id);
                    Ok(ForegroundOutcome::StoppedEarly {
                        elapsed: entry.started_at.elapsed(),
                        reason,
                        stdout,
                        stderr,
                    })
                } else {
                    let snap = entry.snapshot_unread();
                    Ok(ForegroundOutcome::Promoted {
                        job_id: entry.id.clone(),
                        elapsed: entry.started_at.elapsed(),
                        reason,
                        partial_stdout: snap.stdout_delta,
                        partial_stderr: snap.stderr_delta,
                    })
                }
            }
        }
    }

    /// Read incremental stdout/stderr from a background job, optionally waiting up to `wait`
    /// for new output or process exit if nothing new is buffered yet.
    pub async fn read_output(
        &self,
        job_id: &str,
        wait: Duration,
    ) -> Result<JobOutputSnapshot, String> {
        self.read_output_with_options(job_id, wait, None, None)
            .await
    }

    /// Read incremental stdout/stderr from a background job with optional pattern matching
    /// (`until_pattern`) and output-silence early return (`idle_timeout`).
    pub async fn read_output_with_options(
        &self,
        job_id: &str,
        wait: Duration,
        idle_timeout: Option<Duration>,
        until_pattern: Option<&str>,
    ) -> Result<JobOutputSnapshot, String> {
        let entry = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(job_id)
            .cloned()
            .ok_or_else(|| format!("unknown background job `{job_id}`"))?;

        let pattern = until_pattern.filter(|s| !s.is_empty());

        if !wait.is_zero() || pattern.is_some() || idle_timeout.is_some() {
            let effective_wait = if wait.is_zero() && (pattern.is_some() || idle_timeout.is_some())
            {
                Duration::from_secs(30)
            } else {
                wait
            };
            let wait_started = Instant::now();
            let deadline = wait_started + effective_wait;
            loop {
                let notified = entry.notify.notified();
                let now = Instant::now();
                let sleep_for = {
                    let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.status.is_running() {
                        break;
                    }
                    if let Some(pat) = pattern {
                        if st.stdout.unread_contains_pattern(pat)
                            || st.stderr.unread_contains_pattern(pat)
                        {
                            break;
                        }
                    } else if idle_timeout.is_none()
                        && (st.stdout.has_unread() || st.stderr.has_unread())
                    {
                        break;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    if remaining.is_zero() {
                        break;
                    }
                    if let Some(idle) = idle_timeout {
                        let anchor = st.last_output_at.max(wait_started);
                        let idle_rem = (anchor + idle).saturating_duration_since(now);
                        if idle_rem.is_zero() {
                            break;
                        }
                        remaining.min(idle_rem)
                    } else {
                        remaining
                    }
                };
                let _ = tokio::time::timeout(sleep_for, notified).await;
            }
        }

        // If the job just exited, give pipe readers a tiny window to flush final bytes.
        let is_done = !entry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .is_running();
        if is_done {
            wait_for_pipes_eof(&entry, Duration::from_millis(150)).await;
        }

        Ok(entry.snapshot_unread())
    }

    /// List all tracked background jobs.
    pub fn list(&self) -> Vec<JobSummary> {
        let jobs: Vec<Arc<JobEntry>> = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        jobs.into_iter().map(|e| e.summary()).collect()
    }

    /// Atomically collects one-shot completion notices for any tracked background jobs that
    /// finished since the last check (and were not already inspected via `job_output`/`job_kill`).
    pub fn take_completed_notices(&self) -> Vec<String> {
        let jobs: Vec<Arc<JobEntry>> = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut notices = Vec::new();
        for entry in jobs {
            let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.status.is_running() && !st.notified_done {
                st.notified_done = true;
                let unread = st
                    .stdout
                    .total_written
                    .saturating_sub(st.stdout.read_cursor)
                    + st.stderr
                        .total_written
                        .saturating_sub(st.stderr.read_cursor);
                let elapsed = entry.started_at.elapsed().as_secs();
                let status_str = match st.status {
                    JobStatus::Exited(code) => format!("exited ({code})"),
                    JobStatus::Killed => "killed".to_string(),
                    JobStatus::Running => continue,
                };
                notices.push(format!(
                    "{} {status_str} after {elapsed}s ({unread}B unread) — call `job_output` to inspect",
                    entry.id
                ));
            }
        }
        notices
    }

    /// Terminate a background job's entire process group and return its remaining output.
    pub async fn kill(&self, job_id: &str) -> Result<JobOutputSnapshot, String> {
        let entry = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(job_id)
            .cloned()
            .ok_or_else(|| format!("unknown background job `{job_id}`"))?;

        let was_running = {
            let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.status.is_running() {
                st.status = JobStatus::Killed;
                true
            } else {
                false
            }
        };
        if was_running {
            entry.terminate_process_group();
            entry.notify.notify_waiters();
            wait_for_pipes_eof(&entry, Duration::from_millis(300)).await;
        }
        Ok(entry.snapshot_unread())
    }

    /// Terminate every still-running background job.
    pub fn kill_all(&self) {
        let entries: Vec<Arc<JobEntry>> = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for entry in entries {
            let should_kill = {
                let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.status.is_running() {
                    st.status = JobStatus::Killed;
                    true
                } else {
                    false
                }
            };
            if should_kill {
                entry.terminate_process_group();
                entry.notify.notify_waiters();
            }
        }
    }
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        self.kill_all();
    }
}

struct PendingForegroundGuard {
    entry: Option<Arc<JobEntry>>,
}

impl PendingForegroundGuard {
    fn disarm(&mut self) {
        self.entry = None;
    }
}

impl Drop for PendingForegroundGuard {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            let should_kill = {
                let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.status.is_running() {
                    st.status = JobStatus::Killed;
                    true
                } else {
                    false
                }
            };
            if should_kill {
                entry.terminate_process_group();
                entry.notify.notify_waiters();
            }
        }
    }
}

async fn pump_stream<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    entry: Arc<JobEntry>,
    is_stdout: bool,
) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                {
                    let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.last_output_at = Instant::now();
                    if is_stdout {
                        st.stdout.push(&chunk[..n]);
                    } else {
                        st.stderr.push(&chunk[..n]);
                    }
                }
                entry.notify.notify_waiters();
            }
        }
    }
    {
        let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if is_stdout {
            st.stdout.eof = true;
        } else {
            st.stderr.eof = true;
        }
    }
    entry.notify.notify_waiters();
}

async fn wait_for_pipes_eof(entry: &JobEntry, limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        let notified = entry.notify.notified();
        {
            let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stdout.eof && st.stderr.eof {
                return;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        if tokio::time::timeout(remaining, notified).await.is_err() {
            return;
        }
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn take_completed_notices_emits_once_after_background_job_exits() {
        let dir = std::env::temp_dir().join(format!("dive-jobs-notice-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let policy = SandboxPolicy::strict(dir.clone());
        let registry = JobRegistry::new();

        let spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo done-ok".into()],
            cwd: dir.clone(),
            extra_env: std::collections::BTreeMap::new(),
        };
        let summary = registry.spawn(&policy, &spec, "echo".into()).unwrap();
        assert_eq!(summary.id, "job-1");

        // Wait until the short background job finishes.
        for _ in 0..40 {
            if registry.list().iter().all(|j| !j.status.is_running()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let first = registry.take_completed_notices();
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("job-1"));
        assert!(first[0].contains("exited (0)"));

        // Second call must not repeat the already-delivered notice.
        assert!(registry.take_completed_notices().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

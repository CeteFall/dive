use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("path escape blocked: {requested} is outside worktree root {root}")]
    PathEscape { requested: String, root: String },
    #[error("sandbox is in read-only mode; command execution is blocked")]
    ReadOnlyBlocked,
    #[error("command execution timed out after {0:?}")]
    Timeout(Duration),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Declarative isolation policy enforced by every SandboxRunner backend.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub worktree_root: PathBuf,
    pub read_only: bool,
    pub full_access: bool,
    pub allow_network: bool,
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
            allow_network: false,
            timeout: Duration::from_secs(60),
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
            allow_network: true,
            timeout: Duration::from_secs(120),
            scrub_env_prefixes: vec![],
        }
    }

    /// Resolve `candidate` and enforce worktree containment unless `full_access` is enabled.
    pub fn resolve_contained_path(&self, candidate: &Path) -> Result<PathBuf, SandboxError> {
        let root = normalize_lexical(&self.worktree_root);
        let joined = if candidate.is_absolute() {
            normalize_lexical(candidate)
        } else {
            normalize_lexical(&root.join(candidate))
        };

        if !self.full_access && !joined.starts_with(&root) {
            return Err(SandboxError::PathEscape {
                requested: candidate.display().to_string(),
                root: root.display().to_string(),
            });
        }
        Ok(joined)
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
            .stderr(Stdio::piped());

        let child = cmd.spawn()?;
        let output = tokio::time::timeout(policy.timeout, child.wait_with_output())
            .await
            .map_err(|_| SandboxError::Timeout(policy.timeout))??;

        Ok(CommandOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_parent_traversal_escape() {
        let policy = SandboxPolicy::strict(PathBuf::from("/tmp/dive-worktrees/wt-1"));
        assert!(policy.resolve_contained_path(Path::new("src/main.rs")).is_ok());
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
}

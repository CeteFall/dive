use async_trait::async_trait;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("git command failed: {0}")]
    Git(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
}

#[async_trait]
pub trait WorkspaceManager: Send + Sync {
    async fn create_worktree(
        &self,
        name: &str,
        base_ref: &str,
    ) -> Result<WorktreeInfo, WorkspaceError>;
    async fn remove_worktree(&self, path: &Path) -> Result<(), WorkspaceError>;
    async fn diff(&self, worktree_path: &Path) -> Result<String, WorkspaceError>;
}

/// Git-backed workspace & worktree manager.
#[derive(Debug, Clone)]
pub struct GitWorkspace {
    repo_root: PathBuf,
    worktrees_dir: PathBuf,
}

impl GitWorkspace {
    pub fn new(repo_root: PathBuf, worktrees_dir: PathBuf) -> Self {
        Self {
            repo_root,
            worktrees_dir,
        }
    }

    async fn run_git(&self, dir: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .await?;
        if !out.status.success() {
            return Err(WorkspaceError::Git(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

#[async_trait]
impl WorkspaceManager for GitWorkspace {
    async fn create_worktree(
        &self,
        name: &str,
        base_ref: &str,
    ) -> Result<WorktreeInfo, WorkspaceError> {
        tokio::fs::create_dir_all(&self.worktrees_dir).await?;
        let wt_path = self.worktrees_dir.join(name);
        let branch = format!("dive/{name}");
        let wt_str = wt_path.to_string_lossy().to_string();
        self.run_git(
            &self.repo_root,
            &["worktree", "add", "-b", &branch, &wt_str, base_ref],
        )
        .await?;

        Ok(WorktreeInfo {
            name: name.to_string(),
            path: wt_path,
            branch,
        })
    }

    async fn remove_worktree(&self, path: &Path) -> Result<(), WorkspaceError> {
        let p = path.to_string_lossy().to_string();
        self.run_git(&self.repo_root, &["worktree", "remove", "--force", &p])
            .await?;
        Ok(())
    }

    async fn diff(&self, worktree_path: &Path) -> Result<String, WorkspaceError> {
        self.run_git(worktree_path, &["diff", "--no-ext-diff"]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn creates_diffs_and_removes_git_worktree() {
        let base = std::env::temp_dir().join(format!("dive-wt-test-{}", uuid::Uuid::new_v4()));
        let repo = base.join("repo");
        let worktrees = base.join("worktrees");
        tokio::fs::create_dir_all(&repo).await.unwrap();

        let git = |args: &[&str]| {
            let repo = repo.clone();
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            async move {
                let out = Command::new("git")
                    .args(&args)
                    .current_dir(&repo)
                    .output()
                    .await
                    .unwrap();
                assert!(
                    out.status.success(),
                    "git {:?} failed: {}",
                    args,
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        };

        git(&["init", "-b", "main"]).await;
        git(&["config", "user.email", "whale@dive.local"]).await;
        git(&["config", "user.name", "Dive Whale"]).await;
        git(&["config", "commit.gpgsign", "false"]).await;
        tokio::fs::write(repo.join("hello.txt"), "ocean v1\n")
            .await
            .unwrap();
        git(&["add", "."]).await;
        git(&["commit", "-m", "init"]).await;

        let ws = GitWorkspace::new(repo.clone(), worktrees.clone());
        let wt = ws.create_worktree("pod-1", "HEAD").await.unwrap();
        assert_eq!(wt.branch, "dive/pod-1");
        assert!(wt.path.exists());

        tokio::fs::write(wt.path.join("hello.txt"), "ocean v2\n")
            .await
            .unwrap();
        let diff = ws.diff(&wt.path).await.unwrap();
        assert!(diff.contains("-ocean v1"));
        assert!(diff.contains("+ocean v2"));

        ws.remove_worktree(&wt.path).await.unwrap();
        assert!(!wt.path.exists());

        let _ = tokio::fs::remove_dir_all(&base).await;
    }
}

use dive_proto::{GitWorktreeInfo, WorktreeListSnapshot};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    Err(if detail.is_empty() {
        format!("git {} failed with status {}", args.join(" "), out.status)
    } else {
        detail
    })
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_path_under(path: &Path, root: &Path) -> bool {
    canonical_or_self(path).starts_with(canonical_or_self(root))
}

/// Resolve the primary (main) repository root for any directory inside a Git repo or linked worktree.
pub fn resolve_main_worktree_root(path: &Path) -> Result<PathBuf, String> {
    if !path.exists() {
        return Err(format!("path does not exist: {}", path.display()));
    }
    let out = run_git(path, &["worktree", "list", "--porcelain"])
        .map_err(|_| format!("not a Git repository: {}", path.display()))?;
    for line in out.lines() {
        if let Some(wt) = line.strip_prefix("worktree ").map(str::trim)
            && !wt.is_empty()
        {
            return Ok(canonical_or_self(Path::new(wt)));
        }
    }
    let top = run_git(path, &["rev-parse", "--show-toplevel"])?;
    Ok(canonical_or_self(Path::new(top.trim())))
}

/// Returns `(main_repo_root, branch, is_managed)` when `path` is a linked Git worktree.
pub fn inspect_linked_worktree(
    path: &Path,
    managed_root: &Path,
) -> Option<(String, Option<String>, bool)> {
    if !path.join(".git").is_file() {
        return None;
    }
    let main_root = resolve_main_worktree_root(path).ok()?;
    let canon = canonical_or_self(path);
    if canon == main_root {
        return None;
    }
    let branch = run_git(path, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|b| !b.is_empty() && b != "HEAD");
    Some((
        main_root.display().to_string(),
        branch,
        is_path_under(&canon, managed_root),
    ))
}

fn parse_worktree_porcelain(raw: &str, managed_root: &Path) -> Vec<GitWorktreeInfo> {
    let mut out = Vec::new();
    for block in raw.split("\n\n") {
        let mut path: Option<PathBuf> = None;
        let mut head = String::new();
        let mut branch: Option<String> = None;
        let mut is_bare = false;
        for line in block.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(rest.trim()));
            } else if let Some(rest) = line.strip_prefix("HEAD ") {
                head = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("branch ") {
                let b = rest.trim();
                branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            } else if line == "bare" {
                is_bare = true;
            } else if line == "detached" {
                branch = None;
            }
        }
        let Some(p) = path.filter(|_| !is_bare) else {
            continue;
        };
        let canon = canonical_or_self(&p);
        let is_main = out.is_empty();
        let is_dirty = canon.exists()
            && run_git(&canon, &["status", "--porcelain"])
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
        out.push(GitWorktreeInfo {
            path: canon.display().to_string(),
            branch,
            head_sha: head.chars().take(8).collect(),
            is_main,
            is_dirty,
            is_managed: !is_main && is_path_under(&canon, managed_root),
        });
    }
    out
}

/// List all Git worktrees and candidate base branches for `project_path`.
pub fn list_worktrees(
    project_path: &Path,
    managed_root: &Path,
) -> Result<WorktreeListSnapshot, String> {
    let repo_root = resolve_main_worktree_root(project_path)?;
    let porcelain = run_git(&repo_root, &["worktree", "list", "--porcelain"])?;
    let worktrees = parse_worktree_porcelain(&porcelain, managed_root);

    let current_branch = run_git(project_path, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|b| !b.is_empty() && b != "HEAD");

    let refs_raw = run_git(
        &repo_root,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)",
            "refs/heads",
            "refs/remotes/origin",
        ],
    )
    .unwrap_or_default();

    let mut seen = HashSet::new();
    let branches: Vec<String> = refs_raw
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty() && *r != "origin" && *r != "origin/HEAD")
        .filter(|r| seen.insert((*r).to_string()))
        .map(ToOwned::to_owned)
        .collect();

    let default_branch = run_git(
        &repo_root,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .or_else(|| {
        ["origin/main", "main", "origin/master", "master"]
            .into_iter()
            .find(|c| branches.iter().any(|b| b == c))
            .map(ToOwned::to_owned)
    })
    .or_else(|| current_branch.clone());

    Ok(WorktreeListSnapshot {
        repo_root: repo_root.display().to_string(),
        current_branch,
        default_branch,
        branches,
        worktrees,
    })
}

pub fn sanitize_slug(raw: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "session".into()
    } else {
        trimmed.into()
    }
}

/// Create a Dive-managed isolated Git worktree for `project_path` under `managed_root`.
pub fn create_worktree(
    project_path: &Path,
    managed_root: &Path,
    branch: Option<&str>,
    base_ref: Option<&str>,
    title_hint: Option<&str>,
) -> Result<GitWorktreeInfo, String> {
    let repo_root = resolve_main_worktree_root(project_path)?;
    let repo_slug = sanitize_slug(
        repo_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo"),
        32,
    );

    let short_id = &Uuid::new_v4().simple().to_string()[..6];
    let explicit_branch = branch
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mut branch_name = explicit_branch.clone().unwrap_or_else(|| {
        let hint = title_hint
            .map(|h| sanitize_slug(h, 24))
            .unwrap_or_else(|| "worktree".into());
        format!("dive/{hint}-{short_id}")
    });

    let repo_wt_parent = managed_root.join(&repo_slug);
    std::fs::create_dir_all(&repo_wt_parent)
        .map_err(|e| format!("failed to create worktrees directory: {e}"))?;

    let dir_slug = sanitize_slug(&branch_name.replace('/', "-"), 40);
    let mut dest = repo_wt_parent.join(&dir_slug);
    if dest.exists() {
        dest = repo_wt_parent.join(format!("{dir_slug}-{short_id}"));
    }

    let branch_exists = run_git(
        &repo_root,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch_name}"),
        ],
    )
    .is_ok();

    let dest_str = dest.to_string_lossy().into_owned();
    if branch_exists && explicit_branch.is_some() {
        run_git(&repo_root, &["worktree", "add", &dest_str, &branch_name])?;
    } else {
        if branch_exists {
            branch_name = format!(
                "{branch_name}-{}",
                &Uuid::new_v4().simple().to_string()[..4]
            );
        }
        let base = base_ref
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("HEAD");
        run_git(
            &repo_root,
            &["worktree", "add", "-b", &branch_name, &dest_str, base],
        )?;
    }

    let canon = canonical_or_self(&dest);
    let head_sha = run_git(&canon, &["rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Ok(GitWorktreeInfo {
        path: canon.display().to_string(),
        branch: Some(branch_name),
        head_sha,
        is_main: false,
        is_dirty: false,
        is_managed: true,
    })
}

/// Remove a linked Git worktree safely (never removes the primary repository checkout).
pub fn remove_worktree(
    project_path: &Path,
    managed_root: &Path,
    worktree_path: &Path,
    force: bool,
    delete_branch: bool,
) -> Result<(), String> {
    let snap = list_worktrees(project_path, managed_root)?;
    let repo_root = PathBuf::from(&snap.repo_root);
    let target_canon = canonical_or_self(worktree_path);

    let entry = snap
        .worktrees
        .iter()
        .find(|w| canonical_or_self(Path::new(&w.path)) == target_canon)
        .ok_or_else(|| {
            format!(
                "worktree not found in repository: {}",
                worktree_path.display()
            )
        })?;

    if entry.is_main {
        return Err("cannot remove the primary repository checkout".into());
    }
    if entry.is_dirty && !force {
        return Err(
            "worktree has uncommitted changes; commit/discard them or retry with --force".into(),
        );
    }

    let target_str = target_canon.to_string_lossy().into_owned();
    let args: &[&str] = if force {
        &["worktree", "remove", "--force", &target_str]
    } else {
        &["worktree", "remove", &target_str]
    };
    run_git(&repo_root, args)?;
    let _ = run_git(&repo_root, &["worktree", "prune"]);

    if delete_branch && let Some(ref br) = entry.branch {
        let _ = run_git(&repo_root, &["branch", if force { "-D" } else { "-d" }, br]);
    }
    Ok(())
}

/// Prune stale worktree administrative metadata in `project_path`.
pub fn prune_worktrees(project_path: &Path) -> Result<(), String> {
    let repo_root = resolve_main_worktree_root(project_path)?;
    run_git(&repo_root, &["worktree", "prune"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_list_dirty_guard_and_remove_worktree() {
        let base = std::env::temp_dir().join(format!("dive-wt-test-{}", Uuid::new_v4()));
        let repo = base.join("sample-repo");
        let managed = base.join("managed-worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]).unwrap();
        run_git(&repo, &["config", "user.email", "dive@example.com"]).unwrap();
        run_git(&repo, &["config", "user.name", "Dive Test"]).unwrap();
        std::fs::write(repo.join("README.md"), "# sample\n").unwrap();
        run_git(&repo, &["add", "README.md"]).unwrap();
        run_git(&repo, &["commit", "-m", "initial commit"]).unwrap();

        let created = create_worktree(
            &repo,
            &managed,
            Some("feat/worktree-test"),
            Some("main"),
            None,
        )
        .unwrap();
        let wt_path = PathBuf::from(&created.path);
        assert!(wt_path.join("README.md").is_file());
        assert!(created.is_managed);

        let linked = inspect_linked_worktree(&wt_path, &managed).unwrap();
        assert_eq!(PathBuf::from(&linked.0), canonical_or_self(&repo));
        assert_eq!(linked.1.as_deref(), Some("feat/worktree-test"));

        std::fs::write(wt_path.join("notes.txt"), "dirty\n").unwrap();
        assert!(remove_worktree(&repo, &managed, &wt_path, false, true).is_err());
        assert!(remove_worktree(&repo, &managed, &repo, true, false).is_err());

        remove_worktree(&repo, &managed, &wt_path, true, true).unwrap();
        assert!(!wt_path.exists());
        assert_eq!(list_worktrees(&repo, &managed).unwrap().worktrees.len(), 1);

        let _ = std::fs::remove_dir_all(&base);
    }
}

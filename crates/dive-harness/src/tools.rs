use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use dive_llm::ToolSchema;
use dive_sandbox::CommandSpec;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const MAX_TOOL_OUTPUT_BYTES: usize = 24_000;
const DEFAULT_READ_LINE_WINDOW: usize = 400;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".dive", "dist", "build"];

/// Register Dive's default built-in coding tools, all strictly confined to `SandboxPolicy`.
pub fn register_default_tools(registry: &mut ToolRegistry) {
    registry.register(Arc::new(ReadFileTool));
    registry.register(Arc::new(WriteFileTool));
    registry.register(Arc::new(ListDirTool));
    registry.register(Arc::new(FindFilesTool));
    registry.register(Arc::new(SearchTextTool));
    registry.register(Arc::new(RunCommandTool));
}

fn truncate_output(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let head_budget = (max_bytes * 2) / 3;
    let tail_budget = max_bytes - head_budget;
    let mut head_end = head_budget.min(s.len());
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len().saturating_sub(tail_budget);
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = s.len().saturating_sub(head_end + (s.len() - tail_start));
    format!(
        "{}\n... [truncated {omitted} bytes] ...\n{}",
        &s[..head_end],
        &s[tail_start..]
    )
}

fn looks_like_shell_expr(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_whitespace() || matches!(c, '|' | '&' | ';' | '>' | '<' | '*' | '?' | '$' | '~' | '`')
    })
}

fn shell_command_spec(cmd: String, cwd: std::path::PathBuf) -> CommandSpec {
    #[cfg(windows)]
    let (program, args) = ("cmd".to_string(), vec!["/C".to_string(), cmd]);
    #[cfg(not(windows))]
    let (program, args) = ("/bin/sh".to_string(), vec!["-c".to_string(), cmd]);
    CommandSpec {
        program,
        args,
        cwd,
        extra_env: BTreeMap::new(),
    }
}

fn walk_workspace_files(root: &Path, base: &Path, out: &mut Vec<std::path::PathBuf>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        if out.len() >= limit {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if SKIP_DIRS.iter().any(|d| *d == name_str) {
                continue;
            }
            walk_workspace_files(&entry.path(), base, out, limit);
        } else if ft.is_file() {
            out.push(entry.path());
        }
    }
}

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "read_file".into(),
            description: "Read a UTF-8 text file strictly inside the active worktree.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside worktree" },
                    "start_line": { "type": "integer", "description": "1-based start line (optional)" },
                    "end_line": { "type": "integer", "description": "1-based inclusive end line (optional)" }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let rel = args["path"]
            .as_str()
            .ok_or_else(|| "missing string argument `path`".to_string())?;
        let resolved = ctx
            .policy
            .resolve_contained_path(Path::new(rel))
            .map_err(|e| e.to_string())?;
        let text = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|e| format!("failed to read {rel}: {e}"))?;

        let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
        let explicit_end = args["end_line"].as_u64().map(|n| n as usize);
        let all_lines: Vec<&str> = text.lines().collect();
        let total_lines = all_lines.len();
        let end = explicit_end.unwrap_or_else(|| (start + DEFAULT_READ_LINE_WINDOW - 1).min(total_lines));
        let mut lines: Vec<String> = all_lines
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| {
                let ln = idx + 1;
                if ln < start || ln > end {
                    return None;
                }
                Some(format!("{ln}: {line}"))
            })
            .collect();
        if explicit_end.is_none() && end < total_lines {
            lines.push(format!(
                "... [showing lines {start}-{end} of {total_lines}; pass start_line/end_line to read more]"
            ));
        }
        Ok(truncate_output(&lines.join("\n"), MAX_TOOL_OUTPUT_BYTES))
    }
}

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "write_file".into(),
            description: "Write UTF-8 content to a file strictly inside the active worktree."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside worktree" },
                    "content": { "type": "string", "description": "Full file content" }
                },
                "required": ["path", "content"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        if ctx.policy.read_only {
            return Err("sandbox is in read-only mode; write_file is blocked".to_string());
        }
        let rel = args["path"]
            .as_str()
            .ok_or_else(|| "missing string argument `path`".to_string())?;
        let content = args["content"]
            .as_str()
            .ok_or_else(|| "missing string argument `content`".to_string())?;

        let resolved = ctx
            .policy
            .resolve_contained_path(Path::new(rel))
            .map_err(|e| e.to_string())?;
        if let Some(parent) = resolved.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("failed to create parent dirs: {e}"))?;
        }
        tokio::fs::write(&resolved, content)
            .await
            .map_err(|e| format!("failed to write {rel}: {e}"))?;
        Ok(format!("wrote {} bytes to {rel}", content.len()))
    }
}

pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_dir".into(),
            description: "List files and directories strictly inside the active worktree.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative directory path (default '.')" }
                }
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let rel = args["path"].as_str().unwrap_or(".");
        let resolved = ctx
            .policy
            .resolve_contained_path(Path::new(rel))
            .map_err(|e| e.to_string())?;

        let mut dir = tokio::fs::read_dir(&resolved)
            .await
            .map_err(|e| format!("failed to read dir {rel}: {e}"))?;
        let mut entries = Vec::new();
        while let Some(entry) = dir.next_entry().await.map_err(|e| e.to_string())? {
            let file_type = entry.file_type().await.map_err(|e| e.to_string())?;
            let suffix = if file_type.is_dir() { "/" } else { "" };
            entries.push(format!("{}{}", entry.file_name().to_string_lossy(), suffix));
        }
        entries.sort();
        Ok(entries.join("\n"))
    }
}

pub struct FindFilesTool;

#[async_trait]
impl Tool for FindFilesTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "find_files".into(),
            description: "Recursively list files inside the active worktree (automatically skipping .git, target, node_modules, .dive) with line counts.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative directory path (default '.')" },
                    "query": { "type": "string", "description": "Optional case-insensitive path substring filter (e.g. 'app', '.rs')" },
                    "extension": { "type": "string", "description": "Optional file extension without dot (e.g. 'rs', 'toml')" }
                }
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let rel = args["path"].as_str().unwrap_or(".");
        let resolved = ctx
            .policy
            .resolve_contained_path(Path::new(rel))
            .map_err(|e| e.to_string())?;
        let query = args["query"].as_str().map(|s| s.to_ascii_lowercase());
        let ext = args["extension"]
            .as_str()
            .map(|s| s.trim_start_matches('.').to_ascii_lowercase());

        let root = ctx.policy.worktree_root.clone();
        let out = tokio::task::spawn_blocking(move || {
            let mut files = Vec::new();
            walk_workspace_files(&resolved, &root, &mut files, 1500);
            let mut lines = Vec::new();
            let mut total_matched = 0usize;
            for f in files {
                let display = f
                    .strip_prefix(&root)
                    .unwrap_or(&f)
                    .to_string_lossy()
                    .into_owned();
                if let Some(ref q) = query {
                    if !display.to_ascii_lowercase().contains(q) {
                        continue;
                    }
                }
                if let Some(ref e) = ext {
                    let fext = f
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_default();
                    if fext != *e {
                        continue;
                    }
                }
                total_matched += 1;
                if lines.len() < 200 {
                    let meta_str = match std::fs::read(&f) {
                        Ok(bytes) if bytes.len() <= 512_000 && !bytes.contains(&0) => {
                            let lc = bytes.iter().filter(|&&b| b == b'\n').count()
                                + usize::from(!bytes.is_empty() && *bytes.last().unwrap() != b'\n');
                            format!("{display} ({lc} lines)")
                        }
                        Ok(bytes) => format!("{display} ({} bytes)", bytes.len()),
                        Err(_) => display,
                    };
                    lines.push(meta_str);
                }
            }
            if total_matched == 0 {
                return "No files matched.".to_string();
            }
            if total_matched > lines.len() {
                lines.push(format!("... [showing {} of {} matched files]", lines.len(), total_matched));
            }
            lines.join("\n")
        })
        .await
        .map_err(|e| format!("find_files failed: {e}"))?;
        Ok(out)
    }
}

pub struct SearchTextTool;

#[async_trait]
impl Tool for SearchTextTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "search_text".into(),
            description: "Search UTF-8 workspace files for a text substring (skipping .git, target, node_modules, .dive). Returns path:line: text; returns 'No matches found.' without error when nothing matches.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Substring to search for" },
                    "path": { "type": "string", "description": "Optional relative directory or file path (default '.')" },
                    "extension": { "type": "string", "description": "Optional file extension filter without dot (e.g. 'rs')" },
                    "case_sensitive": { "type": "boolean", "description": "Match case strictly (default false)" }
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let query = args["query"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing non-empty string argument `query`".to_string())?
            .to_string();
        let rel = args["path"].as_str().unwrap_or(".");
        let resolved = ctx
            .policy
            .resolve_contained_path(Path::new(rel))
            .map_err(|e| e.to_string())?;
        let ext = args["extension"]
            .as_str()
            .map(|s| s.trim_start_matches('.').to_ascii_lowercase());
        let case_sensitive = args["case_sensitive"].as_bool().unwrap_or(false);
        let root = ctx.policy.worktree_root.clone();

        let out = tokio::task::spawn_blocking(move || {
            let mut files = Vec::new();
            if resolved.is_file() {
                files.push(resolved);
            } else {
                walk_workspace_files(&resolved, &root, &mut files, 1500);
            }
            let needle_lower = query.to_ascii_lowercase();
            let mut hits = Vec::new();
            let mut total_hits = 0usize;
            for f in files {
                if let Some(ref e) = ext {
                    let fext = f
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_default();
                    if fext != *e {
                        continue;
                    }
                }
                let Ok(bytes) = std::fs::read(&f) else { continue };
                if bytes.len() > 1_000_000 || bytes.contains(&0) {
                    continue;
                }
                let Ok(text) = std::str::from_utf8(&bytes) else { continue };
                let display = f
                    .strip_prefix(&root)
                    .unwrap_or(&f)
                    .to_string_lossy()
                    .into_owned();
                for (idx, line) in text.lines().enumerate() {
                    let matched = if case_sensitive {
                        line.contains(&query)
                    } else {
                        line.to_ascii_lowercase().contains(&needle_lower)
                    };
                    if matched {
                        total_hits += 1;
                        if hits.len() < 100 {
                            let clipped: String = line.trim().chars().take(180).collect();
                            hits.push(format!("{display}:{}: {clipped}", idx + 1));
                        }
                    }
                }
            }
            if total_hits == 0 {
                return "No matches found.".to_string();
            }
            if total_hits > hits.len() {
                hits.push(format!("... [showing {} of {} matches]", hits.len(), total_hits));
            }
            truncate_output(&hits.join("\n"), MAX_TOOL_OUTPUT_BYTES)
        })
        .await
        .map_err(|e| format!("search_text failed: {e}"))?;
        Ok(out)
    }
}

pub struct RunCommandTool;

#[async_trait]
impl Tool for RunCommandTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "run_command".into(),
            description:
                "Execute a shell command inside the active worktree via SandboxRunner (env scrubbed). Prefer passing `command` as a shell command string."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command line to run (e.g. 'git status --short' or 'cargo test --workspace')" },
                    "program": { "type": "string", "description": "Optional direct executable name (legacy alternative to `command`)" },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments when using `program`" },
                    "cwd": { "type": "string", "description": "Relative cwd inside worktree (default '.')" }
                }
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let cwd_rel = args["cwd"].as_str().unwrap_or(".");
        let cwd = ctx
            .policy
            .resolve_contained_path(Path::new(cwd_rel))
            .map_err(|e| e.to_string())?;

        let spec = if let Some(cmd) = args["command"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            shell_command_spec(cmd.to_string(), cwd)
        } else if let Some(program) = args["program"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let cmd_args: Vec<String> = args["args"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if cmd_args.is_empty() && looks_like_shell_expr(program) {
                shell_command_spec(program.to_string(), cwd)
            } else {
                CommandSpec {
                    program: program.to_string(),
                    args: cmd_args,
                    cwd,
                    extra_env: BTreeMap::new(),
                }
            }
        } else {
            return Err("missing string argument `command` (or `program`)".to_string());
        };

        let out = ctx
            .sandbox
            .run(ctx.policy, &spec)
            .await
            .map_err(|e| e.to_string())?;

        let stdout = truncate_output(&out.stdout, MAX_TOOL_OUTPUT_BYTES);
        let stderr = truncate_output(&out.stderr, MAX_TOOL_OUTPUT_BYTES / 2);
        let combined = if stderr.trim().is_empty() {
            format!("exit_code: {}\nstdout:\n{}", out.exit_code, stdout)
        } else {
            format!("exit_code: {}\nstdout:\n{}\nstderr:\n{}", out.exit_code, stdout, stderr)
        };
        // Exit code 1 with empty stderr is the normal "no match" status for grep/rg/diff/test.
        if out.exit_code == 0 || (out.exit_code == 1 && out.stderr.trim().is_empty()) {
            Ok(combined)
        } else {
            Err(combined)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_sandbox::{LocalProcessSandbox, SandboxPolicy};

    #[tokio::test]
    async fn read_only_allows_read_and_list_but_blocks_write_and_exec() {
        let dir = std::env::temp_dir().join(format!(
            "dive-tools-ro-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "line1\nline2\n").unwrap();

        let policy = SandboxPolicy::read_only(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            policy: &policy,
            sandbox: &sandbox,
        };

        let read_out = ReadFileTool
            .execute(&ctx, json!({"path": "hello.txt"}))
            .await
            .unwrap();
        assert!(read_out.contains("1: line1"));

        let list_out = ListDirTool.execute(&ctx, json!({})).await.unwrap();
        assert!(list_out.contains("hello.txt"));

        let write_err = WriteFileTool
            .execute(&ctx, json!({"path": "new.txt", "content": "x"}))
            .await
            .unwrap_err();
        assert!(write_err.contains("read-only"));

        let cmd_err = RunCommandTool
            .execute(&ctx, json!({"program": "echo", "args": ["hi"]}))
            .await
            .unwrap_err();
        assert!(cmd_err.contains("read-only"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

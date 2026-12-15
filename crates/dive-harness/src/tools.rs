use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use dive_llm::ToolSchema;
use dive_sandbox::CommandSpec;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// Register Dive's default built-in coding tools, all strictly confined to `SandboxPolicy`.
pub fn register_default_tools(registry: &mut ToolRegistry) {
    registry.register(Arc::new(ReadFileTool));
    registry.register(Arc::new(WriteFileTool));
    registry.register(Arc::new(ListDirTool));
    registry.register(Arc::new(RunCommandTool));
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
        let end = args["end_line"].as_u64().map(|n| n as usize);
        let lines: Vec<String> = text
            .lines()
            .enumerate()
            .filter_map(|(idx, line)| {
                let ln = idx + 1;
                if ln < start {
                    return None;
                }
                if let Some(max_ln) = end {
                    if ln > max_ln {
                        return None;
                    }
                }
                Some(format!("{ln}: {line}"))
            })
            .collect();
        Ok(lines.join("\n"))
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

pub struct RunCommandTool;

#[async_trait]
impl Tool for RunCommandTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "run_command".into(),
            description:
                "Execute a program inside the active worktree via SandboxRunner (env scrubbed)."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "program": { "type": "string", "description": "Executable name (e.g. cargo, git, rg)" },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "cwd": { "type": "string", "description": "Relative cwd inside worktree (default '.')" }
                },
                "required": ["program"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let program = args["program"]
            .as_str()
            .ok_or_else(|| "missing string argument `program`".to_string())?
            .to_string();
        let cmd_args: Vec<String> = args["args"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let cwd_rel = args["cwd"].as_str().unwrap_or(".");
        let cwd = ctx
            .policy
            .resolve_contained_path(Path::new(cwd_rel))
            .map_err(|e| e.to_string())?;

        let out = ctx
            .sandbox
            .run(
                ctx.policy,
                &CommandSpec {
                    program,
                    args: cmd_args,
                    cwd,
                    extra_env: BTreeMap::new(),
                },
            )
            .await
            .map_err(|e| e.to_string())?;

        let combined = format!(
            "exit_code: {}\nstdout:\n{}\nstderr:\n{}",
            out.exit_code, out.stdout, out.stderr
        );
        if out.exit_code == 0 {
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

use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use dive_llm::{ModelProvider, ToolSchema};
use dive_sandbox::CommandSpec;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const MAX_TOOL_OUTPUT_BYTES: usize = 24_000;
const DEFAULT_READ_LINE_WINDOW: usize = 1000;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".dive", "dist", "build"];

/// Register Dive's default built-in coding tools, all strictly confined to `SandboxPolicy`.
pub fn register_default_tools(registry: &mut ToolRegistry) {
    registry.register(Arc::new(ReadFileTool));
    registry.register(Arc::new(EditFileTool));
    registry.register(Arc::new(WriteFileTool));
    registry.register(Arc::new(ListDirTool));
    registry.register(Arc::new(FindFilesTool));
    registry.register(Arc::new(SearchTextTool));
    registry.register(Arc::new(RunCommandTool));
}

/// Register provider-backed web search and URL fetch tools (`web_search`, `web_fetch`).
/// Safe to register in both Project mode and No Project mode.
pub fn register_web_tools(registry: &mut ToolRegistry, provider: Arc<dyn ModelProvider>) {
    registry.register(Arc::new(WebSearchTool::new(provider.clone())));
    registry.register(Arc::new(WebFetchTool::new(provider)));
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

fn walk_workspace_files(root: &Path, out: &mut Vec<std::path::PathBuf>, limit: usize) {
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
            walk_workspace_files(&entry.path(), out, limit);
        } else if ft.is_file() {
            out.push(entry.path());
        }
    }
}

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn is_read_only(&self) -> bool {
        true
    }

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
        use tokio::io::AsyncBufReadExt;

        let rel = args["path"]
            .as_str()
            .ok_or_else(|| "missing string argument `path`".to_string())?;
        let resolved = ctx
            .policy
            .resolve_contained_path(Path::new(rel))
            .map_err(|e| e.to_string())?;
        let file = tokio::fs::File::open(&resolved)
            .await
            .map_err(|e| format!("failed to read {rel}: {e}"))?;

        let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
        let explicit_end = args["end_line"].as_u64().map(|n| n as usize);
        let window_end = explicit_end.unwrap_or(start + DEFAULT_READ_LINE_WINDOW - 1);

        let mut reader = tokio::io::BufReader::new(file);
        let mut buf = Vec::new();
        let mut lines = Vec::new();
        let mut ln = 0usize;
        let mut collected_bytes = 0usize;
        let mut last_shown_ln = 0usize;
        let mut hit_byte_cap = false;
        loop {
            buf.clear();
            let n = reader
                .read_until(b'\n', &mut buf)
                .await
                .map_err(|e| format!("failed to read {rel}: {e}"))?;
            if n == 0 {
                break;
            }
            ln += 1;
            if ln >= start && ln <= window_end && !hit_byte_cap {
                let raw = String::from_utf8_lossy(&buf);
                let trimmed = raw.trim_end_matches(['\r', '\n']);
                let formatted = format!("{ln}: {trimmed}");
                if !lines.is_empty()
                    && collected_bytes + formatted.len() + 1 > MAX_TOOL_OUTPUT_BYTES
                {
                    hit_byte_cap = true;
                } else {
                    collected_bytes += formatted.len() + 1;
                    last_shown_ln = ln;
                    lines.push(formatted);
                }
            }
        }
        let has_more = last_shown_ln < ln;
        if has_more && (explicit_end.is_none() || hit_byte_cap) {
            let shown_end = last_shown_ln.max(start);
            lines.push(format!(
                "... [showing lines {start}-{shown_end} of {ln} total; pass start_line/end_line to read more]"
            ));
        }
        Ok(truncate_output(&lines.join("\n"), MAX_TOOL_OUTPUT_BYTES))
    }
}

pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "edit_file".into(),
            description: "Make a targeted string replacement in an existing UTF-8 file strictly inside the active worktree. Fails if `old_string` is not found or matches multiple locations unless `replace_all` is true.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside worktree" },
                    "old_string": { "type": "string", "description": "Exact existing text to replace" },
                    "new_string": { "type": "string", "description": "Replacement text" },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)" }
                },
                "required": ["path", "old_string", "new_string"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        if ctx.policy.read_only {
            return Err("sandbox is in read-only mode; edit_file is blocked".to_string());
        }
        let rel = args["path"]
            .as_str()
            .ok_or_else(|| "missing string argument `path`".to_string())?;
        let old_str = args["old_string"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing non-empty string argument `old_string`".to_string())?;
        let new_str = args["new_string"]
            .as_str()
            .ok_or_else(|| "missing string argument `new_string`".to_string())?;
        let replace_all = args["replace_all"].as_bool().unwrap_or(false);

        let resolved = ctx
            .policy
            .resolve_contained_path(Path::new(rel))
            .map_err(|e| e.to_string())?;
        let content = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|e| format!("failed to read {rel}: {e}"))?;

        let count = content.matches(old_str).count();
        if count == 0 {
            return Err(format!("`old_string` not found in {rel}"));
        }
        if count > 1 && !replace_all {
            return Err(format!(
                "`old_string` matched {count} locations in {rel}; include more surrounding context or pass `replace_all: true`"
            ));
        }
        let updated = if replace_all {
            content.replace(old_str, new_str)
        } else {
            content.replacen(old_str, new_str, 1)
        };
        tokio::fs::write(&resolved, &updated)
            .await
            .map_err(|e| format!("failed to write {rel}: {e}"))?;
        let replaced = if replace_all { count } else { 1 };
        Ok(format!("edited {rel} ({replaced} replacement(s))"))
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
    fn is_read_only(&self) -> bool {
        true
    }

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
    fn is_read_only(&self) -> bool {
        true
    }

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
            walk_workspace_files(&resolved, &mut files, 1500);
            let mut lines = Vec::new();
            let mut total_matched = 0usize;
            for f in files {
                let display = f
                    .strip_prefix(&root)
                    .unwrap_or(&f)
                    .to_string_lossy()
                    .into_owned();
                if let Some(ref q) = query
                    && !display.to_ascii_lowercase().contains(q)
                {
                    continue;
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
                    let meta_str = match std::fs::metadata(&f) {
                        Ok(m) => format!("{display} ({} bytes)", m.len()),
                        Err(_) => display,
                    };
                    lines.push(meta_str);
                }
            }
            if total_matched == 0 {
                return "No files matched.".to_string();
            }
            if total_matched > lines.len() {
                lines.push(format!(
                    "... [showing {} of {} matched files]",
                    lines.len(),
                    total_matched
                ));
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
    fn is_read_only(&self) -> bool {
        true
    }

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
                walk_workspace_files(&resolved, &mut files, 1500);
            }
            let needle_is_ascii = query.is_ascii();
            let needle_lower = if needle_is_ascii {
                query.to_ascii_lowercase()
            } else {
                query.to_lowercase()
            };
            let needle_lower_bytes = needle_lower.as_bytes();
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
                let Ok(bytes) = std::fs::read(&f) else {
                    continue;
                };
                if bytes.len() > 1_000_000 || bytes.contains(&0) {
                    continue;
                }
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    continue;
                };
                let display = f
                    .strip_prefix(&root)
                    .unwrap_or(&f)
                    .to_string_lossy()
                    .into_owned();
                for (idx, line) in text.lines().enumerate() {
                    let matched = if case_sensitive {
                        line.contains(&query)
                    } else if needle_is_ascii {
                        contains_ascii_case_insensitive(line.as_bytes(), needle_lower_bytes)
                    } else {
                        line.to_lowercase().contains(&needle_lower)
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
                hits.push(format!(
                    "... [showing {} of {} matches]",
                    hits.len(),
                    total_hits
                ));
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
    fn is_read_only_call(&self, args: &Value) -> bool {
        if let Some(cmd) = args["command"].as_str() {
            return is_read_only_shell_command(cmd);
        }
        if let Some(prog) = args["program"].as_str() {
            let mut full = prog.to_string();
            if let Some(arr) = args["args"].as_array() {
                for a in arr.iter().filter_map(Value::as_str) {
                    full.push(' ');
                    full.push_str(a);
                }
            }
            return is_read_only_shell_command(&full);
        }
        false
    }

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
                    "cwd": { "type": "string", "description": "Relative cwd inside worktree (default '.')" },
                    "timeout_secs": { "type": "integer", "description": "Optional per-command timeout in seconds (5..=600)" }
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

        let spec = if let Some(cmd) = args["command"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            shell_command_spec(cmd.to_string(), cwd)
        } else if let Some(program) = args["program"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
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

        let custom_policy = args["timeout_secs"].as_u64().map(|secs| {
            let mut p = ctx.policy.clone();
            p.timeout = std::time::Duration::from_secs(secs.clamp(5, 600));
            p
        });
        let effective_policy = custom_policy.as_ref().unwrap_or(ctx.policy);

        let out = ctx
            .sandbox
            .run(effective_policy, &spec)
            .await
            .map_err(|e| e.to_string())?;

        let stdout = truncate_output(&out.stdout, MAX_TOOL_OUTPUT_BYTES);
        let stderr = truncate_output(&out.stderr, MAX_TOOL_OUTPUT_BYTES / 2);
        let combined = if stderr.trim().is_empty() {
            format!("exit_code: {}\nstdout:\n{}", out.exit_code, stdout)
        } else {
            format!(
                "exit_code: {}\nstdout:\n{}\nstderr:\n{}",
                out.exit_code, stdout, stderr
            )
        };
        // Exit code 1 with empty stderr is the normal "no match" status for grep/rg/diff/test.
        if out.exit_code == 0 || (out.exit_code == 1 && out.stderr.trim().is_empty()) {
            Ok(combined)
        } else {
            Err(combined)
        }
    }
}

pub struct WebSearchTool {
    provider: Arc<dyn ModelProvider>,
}

impl WebSearchTool {
    pub fn new(provider: Arc<dyn ModelProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn is_read_only(&self) -> bool {
        true
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "web_search".into(),
            description: "Search the public web for external projects, documentation, APIs, or current facts not available in the local workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query (supports site:, quoted phrases, etc.)" },
                    "count": { "type": "integer", "description": "Number of results to return (default 8, max 20)" }
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let query = args["query"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing non-empty string argument `query`".to_string())?;
        let count = args["count"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
        let out = self
            .provider
            .web_search(query, count)
            .await
            .map_err(|e| format!("web_search failed: {e}"))?;
        Ok(truncate_output(&out, MAX_TOOL_OUTPUT_BYTES))
    }
}

pub struct WebFetchTool {
    provider: Arc<dyn ModelProvider>,
}

impl WebFetchTool {
    pub fn new(provider: Arc<dyn ModelProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn is_read_only(&self) -> bool {
        true
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "web_fetch".into(),
            description: "Fetch a public HTTP/HTTPS web page or documentation URL and return its readable text/Markdown content.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP or HTTPS URL to fetch" }
                },
                "required": ["url"]
            }),
        }
    }

    async fn execute(&self, _ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let url = args["url"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing non-empty string argument `url`".to_string())?;
        let out = self
            .provider
            .web_fetch(url)
            .await
            .map_err(|e| format!("web_fetch failed: {e}"))?;
        Ok(truncate_output(&out, MAX_TOOL_OUTPUT_BYTES))
    }
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    haystack.windows(n).any(|w| {
        w.iter()
            .zip(needle_lower)
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

/// Conservative classifier for shell commands that are strictly read-only and safe to execute
/// concurrently with other read-only tools. Rejects redirection, chaining, subshells, and mutators.
pub(crate) fn is_read_only_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty()
        || trimmed.contains('>')
        || trimmed.contains('<')
        || trimmed.contains(';')
        || trimmed.contains("&&")
        || trimmed.contains("||")
        || trimmed.contains('&')
        || trimmed.contains('`')
        || trimmed.contains("$(")
        || trimmed.contains('\n')
    {
        return false;
    }
    // Single pipes (`|`) are safe only if EVERY segment is strictly read-only.
    trimmed.split('|').all(is_read_only_shell_segment)
}

fn is_read_only_shell_segment(seg: &str) -> bool {
    let mut parts = seg.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let bin = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    match bin {
        "rg" | "grep" | "ls" | "cat" | "head" | "tail" | "wc" | "pwd" | "which" | "uname"
        | "stat" | "file" | "tree" | "du" | "df" | "realpath" | "dirname" | "basename" | "env"
        | "printenv" | "echo" | "sort" | "uniq" | "cut" => true,
        "find" => !parts.any(|a| {
            matches!(
                a,
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprintf"
            )
        }),
        "git" => {
            // Skip common global git flags like `-C <dir>` or `--no-pager`.
            let mut sub: Option<&str> = None;
            let mut rest: Vec<&str> = Vec::new();
            let mut skip_next = false;
            for tok in parts {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if sub.is_none() {
                    if matches!(tok, "-C" | "-c" | "--git-dir" | "--work-tree") {
                        skip_next = true;
                        continue;
                    }
                    if tok.starts_with('-') {
                        continue;
                    }
                    sub = Some(tok);
                } else {
                    rest.push(tok);
                }
            }
            match sub {
                Some(
                    "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "blame"
                    | "describe" | "grep" | "shortlog",
                ) => true,
                Some("branch") => !rest.iter().any(|a| {
                    matches!(
                        *a,
                        "-d" | "-D" | "-m" | "-M" | "-c" | "-C" | "--delete" | "--move"
                    )
                }),
                _ => false,
            }
        }
        "cargo" => matches!(parts.next(), Some("metadata" | "tree" | "pkgid")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_sandbox::{LocalProcessSandbox, SandboxPolicy};

    #[test]
    fn classifies_read_only_shell_commands_conservatively() {
        assert!(is_read_only_shell_command("git status --short"));
        assert!(is_read_only_shell_command("git -C sub diff HEAD~1"));
        assert!(is_read_only_shell_command("rg foo crates | wc -l"));
        assert!(is_read_only_shell_command("find src -name '*.rs'"));
        assert!(!is_read_only_shell_command("git status > out.txt"));
        assert!(!is_read_only_shell_command("git status && rm -rf tmp"));
        assert!(!is_read_only_shell_command("git checkout main"));
        assert!(!is_read_only_shell_command("git branch -D feat"));
        assert!(!is_read_only_shell_command("find . -delete"));
        assert!(!is_read_only_shell_command("cargo test --workspace"));
        assert!(contains_ascii_case_insensitive(b"Hello World", b"world"));
        assert!(!contains_ascii_case_insensitive(b"Hello World", b"rust"));
    }

    #[tokio::test]
    async fn read_only_allows_read_and_list_but_blocks_write_and_exec() {
        let dir = std::env::temp_dir().join(format!("dive-tools-ro-{}", uuid::Uuid::new_v4()));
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

use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use dive_llm::{ModelProvider, ToolSchema};
use dive_proto::{ThreadEvent, ThreadId};
use dive_sandbox::{CommandSpec, ForegroundOutcome, JobRegistry, PromotionReason, SandboxPolicy};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_TOOL_OUTPUT_BYTES: usize = 64_000;
const DEFAULT_READ_LINE_WINDOW: usize = 2000;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".dive"];
static SPILL_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Register Dive's default built-in coding tools, all strictly confined to `SandboxPolicy`.
pub fn register_default_tools(registry: &mut ToolRegistry) {
    register_default_tools_with_jobs(registry, Arc::new(JobRegistry::new()));
}

/// Register Dive's default built-in coding tools wired to a shared `JobRegistry` so background
/// processes can be managed across tool calls and turns.
pub fn register_default_tools_with_jobs(registry: &mut ToolRegistry, jobs: Arc<JobRegistry>) {
    registry.register(Arc::new(ReadFileTool));
    registry.register(Arc::new(EditFileTool));
    registry.register(Arc::new(MultiEditTool));
    registry.register(Arc::new(WriteFileTool));
    registry.register(Arc::new(ListDirTool));
    registry.register(Arc::new(FindFilesTool));
    registry.register(Arc::new(SearchTextTool));
    registry.register(Arc::new(RunCommandTool::new(jobs.clone())));
    registry.register(Arc::new(JobOutputTool::new(jobs.clone())));
    registry.register(Arc::new(JobListTool::new(jobs.clone())));
    registry.register(Arc::new(JobKillTool::new(jobs)));
    registry.register(Arc::new(TodoWriteTool::default()));
}

/// Register provider-backed web search and URL fetch tools (`web_search`, `web_fetch`).
/// Safe to register in both Project mode and No Project mode.
pub fn register_web_tools(registry: &mut ToolRegistry, provider: Arc<dyn ModelProvider>) {
    registry.register(Arc::new(WebSearchTool::new(provider.clone())));
    registry.register(Arc::new(WebFetchTool::new(provider)));
}

fn truncate_output(s: &str, max_bytes: usize) -> String {
    truncate_with_spill_note(s, max_bytes, None)
}

fn truncate_or_spill_output(
    s: &str,
    max_bytes: usize,
    policy: &SandboxPolicy,
    label: &str,
) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let spill_rel = try_spill_output(s, policy, label);
    truncate_with_spill_note(s, max_bytes, spill_rel.as_deref())
}

fn try_spill_output(s: &str, policy: &SandboxPolicy, label: &str) -> Option<String> {
    if policy.read_only {
        return None;
    }
    let spill_dir = policy.worktree_root.join(".dive").join("spill");
    std::fs::create_dir_all(&spill_dir).ok()?;
    let safe_label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(24)
        .collect();
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SPILL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let filename = format!("{safe_label}-{ts_ms}-{seq}.log");
    let full_path = spill_dir.join(&filename);
    std::fs::write(&full_path, s).ok()?;
    Some(format!(".dive/spill/{filename}"))
}

fn truncate_with_spill_note(s: &str, max_bytes: usize, spill_rel_path: Option<&str>) -> String {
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
    let note = match spill_rel_path {
        Some(rel) => format!(
            "... [truncated {omitted} bytes; full output ({} bytes) saved to `{rel}` — use read_file or search_text to inspect] ...",
            s.len()
        ),
        None => format!("... [truncated {omitted} bytes] ..."),
    };
    format!("{}\n{note}\n{}", &s[..head_end], &s[tail_start..])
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
    let (program, args) = {
        static SHELL: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
        let sh = *SHELL.get_or_init(|| {
            if Path::new("/bin/bash").exists() {
                "/bin/bash"
            } else {
                "/bin/sh"
            }
        });
        (sh.to_string(), vec!["-c".to_string(), cmd])
    };
    let mut extra_env = BTreeMap::new();
    // Standard Unix non-interactive hints so CLI tools natively disable ANSI/pagers without
    // post-hoc output mangling.
    for (k, v) in [("NO_COLOR", "1"), ("PAGER", "cat"), ("GIT_PAGER", "cat")] {
        if std::env::var_os(k).is_none() {
            extra_env.insert(k.to_string(), v.to_string());
        }
    }
    CommandSpec {
        program,
        args,
        cwd,
        extra_env,
    }
}

/// Builds a concise, 1-based line-numbered hint showing the closest matching region in `content`
/// when `old_str` fails to match, helping the model fix stale indentation/text without an extra
/// `read_file` round-trip.
fn format_old_string_mismatch_hint(content: &str, old_str: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return " (file is empty)".to_string();
    }

    let non_empty: Vec<&str> = old_str
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut anchors: Vec<&str> = Vec::new();
    if let Some(&first_sig) = non_empty.iter().find(|l| l.len() >= 6) {
        anchors.push(first_sig);
    }
    if let Some(&longest) = non_empty.iter().max_by_key(|l| l.len())
        && !anchors.contains(&longest)
    {
        anchors.push(longest);
    }
    if let Some(&first) = non_empty.first()
        && !anchors.contains(&first)
    {
        anchors.push(first);
    }

    let mut matched_indices: Vec<usize> = Vec::new();
    for anchor in &anchors {
        let exact: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.trim() == *anchor)
            .map(|(idx, _)| idx)
            .collect();
        if !exact.is_empty() {
            matched_indices = exact;
            break;
        }
        if anchor.len() >= 6 {
            let contains: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.contains(*anchor))
                .map(|(idx, _)| idx)
                .collect();
            if !contains.is_empty() {
                matched_indices = contains;
                break;
            }
        }
    }

    let Some(&first_match) = matched_indices.first() else {
        return format!(
            " (file has {} lines; re-read the target region with `read_file`)",
            lines.len()
        );
    };

    let win_start = first_match.saturating_sub(1);
    let win_end = (first_match + 4).min(lines.len());
    let mut snippet_lines = Vec::with_capacity(win_end - win_start);
    for (offset, line) in lines[win_start..win_end].iter().enumerate() {
        let ln = win_start + offset + 1;
        let clipped: String = line.chars().take(140).collect();
        if line.chars().count() > 140 {
            snippet_lines.push(format!("{ln}: {clipped}..."));
        } else {
            snippet_lines.push(format!("{ln}: {clipped}"));
        }
    }
    let extra = if matched_indices.len() > 1 {
        format!(" (+{} more similar line(s))", matched_indices.len() - 1)
    } else {
        String::new()
    };
    format!(
        "; nearest match around line {}{extra}:\n{}",
        first_match + 1,
        snippet_lines.join("\n")
    )
}

/// Applies `old_str -> new_str` to `content`. Tries exact substring matching first; when
/// `replace_all` is false and exact matching finds 0 hits, falls back to a strictly unique
/// trailing-whitespace/CRLF-normalized line-span match.
fn apply_string_replacement(
    content: &str,
    old_str: &str,
    new_str: &str,
    replace_all: bool,
    rel_label: &str,
) -> Result<(String, usize), String> {
    let count = content.matches(old_str).count();
    if count > 0 {
        if count > 1 && !replace_all {
            return Err(format!(
                "`old_string` matched {count} locations in {rel_label}; include more surrounding context or pass `replace_all: true`"
            ));
        }
        return if replace_all {
            Ok((content.replace(old_str, new_str), count))
        } else {
            Ok((content.replacen(old_str, new_str, 1), 1))
        };
    }
    if replace_all {
        let hint = format_old_string_mismatch_hint(content, old_str);
        return Err(format!("`old_string` not found in {rel_label}{hint}"));
    }

    // Trailing-whitespace & CRLF normalized unique line-window fallback.
    let needle_had_trailing_nl = old_str.ends_with('\n');
    let needle_lines: Vec<&str> = old_str
        .strip_suffix('\n')
        .unwrap_or(old_str)
        .split('\n')
        .map(|l| l.trim_end_matches([' ', '\t', '\r']))
        .collect();
    if needle_lines.is_empty() {
        let hint = format_old_string_mismatch_hint(content, old_str);
        return Err(format!("`old_string` not found in {rel_label}{hint}"));
    }

    let mut content_lines: Vec<(usize, usize, usize, &str)> = Vec::new();
    let mut offset = 0usize;
    for raw_line in content.split_inclusive('\n') {
        let end_with_nl = offset + raw_line.len();
        let without_nl = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let end_no_nl = offset + without_nl.len();
        let norm = without_nl.trim_end_matches([' ', '\t', '\r']);
        content_lines.push((offset, end_no_nl, end_with_nl, norm));
        offset = end_with_nl;
    }

    if content_lines.len() < needle_lines.len() {
        let hint = format_old_string_mismatch_hint(content, old_str);
        return Err(format!("`old_string` not found in {rel_label}{hint}"));
    }

    let mut matched_spans: Vec<(usize, usize)> = Vec::new();
    let win_len = needle_lines.len();
    for start_idx in 0..=content_lines.len() - win_len {
        let all_match = (0..win_len).all(|j| content_lines[start_idx + j].3 == needle_lines[j]);
        if all_match {
            let span_start = content_lines[start_idx].0;
            let last = content_lines[start_idx + win_len - 1];
            let span_end = if needle_had_trailing_nl {
                last.2
            } else {
                last.1
            };
            matched_spans.push((span_start, span_end));
        }
    }

    match matched_spans.as_slice() {
        [(start, end)] => {
            let mut updated = String::with_capacity(content.len() + new_str.len());
            updated.push_str(&content[..*start]);
            updated.push_str(new_str);
            updated.push_str(&content[*end..]);
            Ok((updated, 1))
        }
        [] => {
            let hint = format_old_string_mismatch_hint(content, old_str);
            Err(format!("`old_string` not found in {rel_label}{hint}"))
        }
        many => Err(format!(
            "`old_string` matched {} locations (whitespace-normalized) in {rel_label}; include more surrounding context",
            many.len()
        )),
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

        let (updated, replaced) =
            apply_string_replacement(&content, old_str, new_str, replace_all, rel)?;
        tokio::fs::write(&resolved, &updated)
            .await
            .map_err(|e| format!("failed to write {rel}: {e}"))?;
        Ok(format!("edited {rel} ({replaced} replacement(s))"))
    }
}

/// Atomic multi-hunk / multi-file string replacement tool.
/// Validates every edit in memory first and writes to disk only if all edits succeed,
/// preventing silent no-ops (unlike ad-hoc `python3 str.replace` / `sed` shell scripts) and
/// saving LLM round-trips when updating multiple locations together.
pub struct MultiEditTool;

#[async_trait]
impl Tool for MultiEditTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "multi_edit".into(),
            description: "Apply multiple targeted string replacements atomically across one or more UTF-8 files inside the active worktree (use `old_string: \"\"` to create a new file). All edits are validated in memory first; if any edit fails, zero files are modified. Prefer this over shell `python3`/`sed` patching when changing multiple hunks or files at once.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Optional default relative path inside worktree for edit items that omit `path`" },
                    "edits": {
                        "type": "array",
                        "description": "Ordered list of edits to apply atomically",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Relative path inside worktree (optional if top-level `path` is provided)" },
                                "old_string": { "type": "string", "description": "Exact existing text to replace" },
                                "new_string": { "type": "string", "description": "Replacement text" },
                                "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)" }
                            },
                            "required": ["old_string", "new_string"]
                        }
                    }
                },
                "required": ["edits"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        if ctx.policy.read_only {
            return Err("sandbox is in read-only mode; multi_edit is blocked".to_string());
        }
        let edits = args["edits"]
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| "missing non-empty array argument `edits`".to_string())?;

        let default_path = args["path"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // Phase 1: resolve, read, and apply every edit purely in memory.
        let mut buffers: BTreeMap<std::path::PathBuf, (String, String, usize)> = BTreeMap::new();
        let mut total_replacements = 0usize;

        for (idx, item) in edits.iter().enumerate() {
            let rel = item["path"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(default_path)
                .ok_or_else(|| {
                    format!(
                        "edits[{idx}]: missing non-empty string `path` (provide `edits[{idx}].path` or top-level `path`)"
                    )
                })?;
            let old_str = item["old_string"]
                .as_str()
                .ok_or_else(|| format!("edits[{idx}] ({rel}): missing string `old_string`"))?;
            let new_str = item["new_string"]
                .as_str()
                .ok_or_else(|| format!("edits[{idx}] ({rel}): missing string `new_string`"))?;
            let replace_all = item["replace_all"].as_bool().unwrap_or(false);

            let resolved = ctx
                .policy
                .resolve_contained_path(Path::new(rel))
                .map_err(|e| format!("edits[{idx}] ({rel}): {e}"))?;

            if old_str.is_empty() {
                if buffers.contains_key(&resolved) || resolved.exists() {
                    return Err(format!(
                        "edits[{idx}] ({rel}): `old_string` must be non-empty for existing files (aborted; 0 files modified)"
                    ));
                }
                buffers.insert(resolved.clone(), (rel.to_string(), new_str.to_string(), 1));
                total_replacements += 1;
                continue;
            }

            if !buffers.contains_key(&resolved) {
                let content = tokio::fs::read_to_string(&resolved)
                    .await
                    .map_err(|e| format!("edits[{idx}] ({rel}): failed to read: {e}"))?;
                buffers.insert(resolved.clone(), (rel.to_string(), content, 0));
            }

            let (_, content, file_replacements) = buffers.get_mut(&resolved).unwrap();
            let (updated, replaced) =
                apply_string_replacement(content, old_str, new_str, replace_all, rel).map_err(
                    |err| format!("edits[{idx}] ({rel}): {err} (aborted; 0 files modified)"),
                )?;
            *content = updated;
            *file_replacements += replaced;
            total_replacements += replaced;
        }

        // Phase 2: commit all validated file buffers to disk.
        let mut per_file_summary = Vec::with_capacity(buffers.len());
        for (resolved, (rel, updated, count)) in &buffers {
            if let Some(parent) = resolved.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| format!("failed to create parent dirs for {rel}: {e}"))?;
            }
            tokio::fs::write(resolved, updated)
                .await
                .map_err(|e| format!("failed to write {rel}: {e}"))?;
            per_file_summary.push(format!("{rel} ({count})"));
        }

        Ok(format!(
            "applied {total_replacements} replacement(s) across {} file(s): {}",
            buffers.len(),
            per_file_summary.join(", ")
        ))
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
            walk_workspace_files(&resolved, &mut files, 20_000);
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
                if lines.len() < 500 {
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
            description: "Search UTF-8 workspace files for a substring or regex (skipping .git, target, node_modules, .dive). Uses ripgrep (`rg`) when available with a built-in fallback. Returns path:line: text; returns 'No matches found.' without error when nothing matches.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Substring or regular expression to search for" },
                    "path": { "type": "string", "description": "Optional relative directory or file path (default '.')" },
                    "extension": { "type": "string", "description": "Optional file extension filter without dot (e.g. 'rs')" },
                    "case_sensitive": { "type": "boolean", "description": "Match case strictly (default false)" },
                    "regex": { "type": "boolean", "description": "Treat `query` as a regular expression instead of a literal substring (default false)" },
                    "context_lines": { "type": "integer", "description": "Number of surrounding context lines before and after each match (0..=10, default 0)" }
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
        let use_regex = args["regex"].as_bool().unwrap_or(false);
        let context_lines = args["context_lines"].as_u64().unwrap_or(0).min(10) as usize;
        let policy = ctx.policy.clone();

        // Try fast `rg` backend first when available on PATH.
        if let Some(rg_result) = try_search_with_rg(
            &policy,
            &resolved,
            &query,
            ext.as_deref(),
            case_sensitive,
            use_regex,
            context_lines,
        )
        .await
        {
            return rg_result;
        }

        if use_regex {
            return Err(
                "`regex: true` requires ripgrep (`rg`) on PATH, which was not found".to_string(),
            );
        }

        let root = policy.worktree_root.clone();
        let out = tokio::task::spawn_blocking(move || {
            let mut files = Vec::new();
            if resolved.is_file() {
                files.push(resolved);
            } else {
                walk_workspace_files(&resolved, &mut files, 20_000);
            }
            let needle_is_ascii = query.is_ascii();
            let needle_lower = if needle_is_ascii {
                query.to_ascii_lowercase()
            } else {
                query.to_lowercase()
            };
            let needle_lower_bytes = needle_lower.as_bytes();
            let max_output_lines = if context_lines > 0 { 450 } else { 250 };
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
                if bytes.len() > 4_000_000 || bytes.contains(&0) {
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
                let all_lines: Vec<&str> = text.lines().collect();
                let mut matched_indices = Vec::new();
                for (idx, line) in all_lines.iter().enumerate() {
                    let matched = if case_sensitive {
                        line.contains(&query)
                    } else if needle_is_ascii {
                        contains_ascii_case_insensitive(line.as_bytes(), needle_lower_bytes)
                    } else {
                        line.to_lowercase().contains(&needle_lower)
                    };
                    if matched {
                        total_hits += 1;
                        matched_indices.push(idx);
                    }
                }
                if matched_indices.is_empty() || hits.len() >= max_output_lines {
                    continue;
                }
                if context_lines == 0 {
                    for idx in matched_indices {
                        if hits.len() >= max_output_lines {
                            break;
                        }
                        let clipped: String = all_lines[idx].trim().chars().take(400).collect();
                        hits.push(format!("{display}:{}: {clipped}", idx + 1));
                    }
                } else {
                    let mut emitted = vec![false; all_lines.len()];
                    let mut match_mask = vec![false; all_lines.len()];
                    for &m in &matched_indices {
                        match_mask[m] = true;
                        let lo = m.saturating_sub(context_lines);
                        let hi = (m + context_lines).min(all_lines.len().saturating_sub(1));
                        for flag in &mut emitted[lo..=hi] {
                            *flag = true;
                        }
                    }
                    let mut prev_emitted: Option<usize> = None;
                    for (idx, &show) in emitted.iter().enumerate() {
                        if !show {
                            continue;
                        }
                        if hits.len() >= max_output_lines {
                            break;
                        }
                        if let Some(prev) = prev_emitted
                            && idx > prev + 1
                        {
                            hits.push("--".to_string());
                        }
                        let sep = if match_mask[idx] { ':' } else { '-' };
                        let clipped: String = all_lines[idx].trim_end().chars().take(400).collect();
                        hits.push(format!("{display}:{}{sep} {clipped}", idx + 1));
                        prev_emitted = Some(idx);
                    }
                }
            }
            if total_hits == 0 {
                return "No matches found.".to_string();
            }
            if hits.len() >= max_output_lines && total_hits > max_output_lines {
                hits.push(format!(
                    "... [showing first {max_output_lines} lines across {total_hits} total matches]"
                ));
            }
            truncate_or_spill_output(&hits.join("\n"), MAX_TOOL_OUTPUT_BYTES, &policy, "search")
        })
        .await
        .map_err(|e| format!("search_text failed: {e}"))?;
        Ok(out)
    }
}

async fn try_search_with_rg(
    policy: &SandboxPolicy,
    resolved: &Path,
    query: &str,
    ext: Option<&str>,
    case_sensitive: bool,
    use_regex: bool,
    context_lines: usize,
) -> Option<Result<String, String>> {
    let mut cmd = tokio::process::Command::new("rg");
    cmd.arg("--no-config")
        .arg("--line-number")
        .arg("--no-heading")
        .arg("--with-filename")
        .arg("--color=never")
        .arg("--no-ignore")
        .arg("--max-filesize=4M")
        .arg("--glob=!.git")
        .arg("--glob=!target")
        .arg("--glob=!node_modules")
        .arg("--glob=!.dive");
    if !use_regex {
        cmd.arg("--fixed-strings");
    }
    if !case_sensitive {
        cmd.arg("--ignore-case");
    }
    if context_lines > 0 {
        cmd.arg("-C").arg(context_lines.to_string());
    }
    if let Some(e) = ext {
        cmd.arg("--glob").arg(format!("*.{e}"));
    }
    let target_arg = resolved
        .strip_prefix(&policy.worktree_root)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| resolved.to_path_buf());
    cmd.current_dir(&policy.worktree_root)
        .arg("--")
        .arg(query)
        .arg(&target_arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let output = match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Ok(Err(_)) | Err(_) => return None,
    };

    let code = output.status.code().unwrap_or(-1);
    if code == 1 {
        return Some(Ok("No matches found.".to_string()));
    }
    if code != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Some(Err(if stderr.is_empty() {
            format!("search_text failed (rg exit code {code})")
        } else {
            format!("search_text failed: {stderr}")
        }));
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let root_prefix = format!("{}/", policy.worktree_root.display());
    let max_lines = if context_lines > 0 { 450 } else { 250 };
    let mut lines: Vec<String> = Vec::new();
    let mut total_lines = 0usize;
    for line in raw.lines() {
        total_lines += 1;
        if lines.len() < max_lines {
            let cleaned = line.strip_prefix(&root_prefix).unwrap_or(line);
            let clipped: String = cleaned.chars().take(420).collect();
            lines.push(clipped);
        }
    }
    if lines.is_empty() {
        return Some(Ok("No matches found.".to_string()));
    }
    if total_lines > lines.len() {
        let full_text = raw.into_owned();
        if full_text.len() > MAX_TOOL_OUTPUT_BYTES {
            return Some(Ok(truncate_or_spill_output(
                &full_text,
                MAX_TOOL_OUTPUT_BYTES,
                policy,
                "search",
            )));
        }
        lines.push(format!(
            "... [showing {} of {} lines]",
            lines.len(),
            total_lines
        ));
    }
    Some(Ok(truncate_or_spill_output(
        &lines.join("\n"),
        MAX_TOOL_OUTPUT_BYTES,
        policy,
        "search",
    )))
}

#[derive(Default)]
pub struct RunCommandTool {
    jobs: Option<Arc<JobRegistry>>,
}

impl RunCommandTool {
    pub fn new(jobs: Arc<JobRegistry>) -> Self {
        Self { jobs: Some(jobs) }
    }
}

#[async_trait]
impl Tool for RunCommandTool {
    fn is_read_only_call(&self, args: &Value) -> bool {
        if args["run_in_background"].as_bool().unwrap_or(false) {
            return false;
        }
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
            description: "Execute a shell command inside the active worktree via SandboxRunner (env scrubbed). Prefer passing `command` as a shell command string. Pass `run_in_background: true` for long-running servers, watchers, or slow builds; foreground commands still running after `timeout_secs` (default 30s) or silent with no output for 60s automatically move to a background job.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command line to run (e.g. 'git status --short' or 'cargo test --workspace')" },
                    "program": { "type": "string", "description": "Optional direct executable name (legacy alternative to `command`)" },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments when using `program`" },
                    "cwd": { "type": "string", "description": "Relative cwd inside worktree (default '.')" },
                    "timeout_secs": { "type": "integer", "description": "Optional foreground wait in seconds before auto-promoting to a background job (default 30s when background jobs are enabled)" },
                    "run_in_background": { "type": "boolean", "description": "Start the command immediately in the background and return a job_id (default false)" }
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

        let (spec, label) = if let Some(cmd) = args["command"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            (shell_command_spec(cmd.to_string(), cwd), cmd.to_string())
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
            let label = if cmd_args.is_empty() {
                program.to_string()
            } else {
                format!("{program} {}", cmd_args.join(" "))
            };
            if cmd_args.is_empty() && looks_like_shell_expr(program) {
                (shell_command_spec(program.to_string(), cwd), label)
            } else {
                (
                    CommandSpec {
                        program: program.to_string(),
                        args: cmd_args,
                        cwd,
                        extra_env: BTreeMap::new(),
                    },
                    label,
                )
            }
        } else {
            return Err("missing string argument `command` (or `program`)".to_string());
        };

        const DEFAULT_FOREGROUND_PROMOTE_SECS: u64 = 30;
        let run_in_background = args["run_in_background"].as_bool().unwrap_or(false);
        let custom_policy = if let Some(secs) = args["timeout_secs"].as_u64() {
            let mut p = ctx.policy.clone();
            p.timeout = Duration::from_secs(secs.max(1));
            Some(p)
        } else if !run_in_background && self.jobs.is_some() {
            let capped = ctx
                .policy
                .timeout
                .min(Duration::from_secs(DEFAULT_FOREGROUND_PROMOTE_SECS));
            if capped < ctx.policy.timeout {
                let mut p = ctx.policy.clone();
                p.timeout = capped;
                Some(p)
            } else {
                None
            }
        } else {
            None
        };
        let effective_policy = custom_policy.as_ref().unwrap_or(ctx.policy);

        if run_in_background {
            let Some(ref jobs) = self.jobs else {
                return Err("background jobs are not enabled in this tool registry".to_string());
            };
            let summary = jobs
                .spawn(effective_policy, &spec, label)
                .map_err(|e| e.to_string())?;
            let pid_str = summary
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            return Ok(format!(
                "Started background job {} (pid={pid_str}, cwd={})\ncommand: {}\nUse `job_output` with job_id=\"{}\" to read incremental output, `job_list` to list jobs, or `job_kill` to stop it.",
                summary.id,
                summary.cwd.display(),
                summary.command,
                summary.id
            ));
        }

        if let Some(ref jobs) = self.jobs {
            const DEFAULT_IDLE_PROMOTE_SECS: u64 = 60;
            let idle_promote = (effective_policy.timeout
                > Duration::from_secs(DEFAULT_IDLE_PROMOTE_SECS))
            .then_some(Duration::from_secs(DEFAULT_IDLE_PROMOTE_SECS));
            match jobs
                .run_or_promote_with_idle(effective_policy, &spec, label, idle_promote)
                .await
                .map_err(|e| e.to_string())?
            {
                ForegroundOutcome::Completed(out) => {
                    return Ok(format_command_output(
                        out.exit_code,
                        &out.stdout,
                        &out.stderr,
                        effective_policy,
                    ));
                }
                ForegroundOutcome::Promoted {
                    job_id,
                    elapsed,
                    reason,
                    partial_stdout,
                    partial_stderr,
                } => {
                    let header = match reason {
                        PromotionReason::Timeout => format!(
                            "[command still running after {}s; automatically moved to background job `{job_id}`]",
                            elapsed.as_secs()
                        ),
                        PromotionReason::IdleNoOutput(idle) => format!(
                            "[command produced no new output for {}s (elapsed {}s); automatically moved to background job `{job_id}`]",
                            idle.as_secs(),
                            elapsed.as_secs()
                        ),
                    };
                    let mut msg = format!(
                        "{header}\nYou can continue other work in parallel now — you will automatically receive a `[background notice]` when it finishes, or call `job_output` with job_id=\"{job_id}\" (`wait_secs`) / `job_kill`."
                    );
                    if !partial_stdout.trim().is_empty() {
                        msg.push_str("\npartial stdout:\n");
                        msg.push_str(&truncate_or_spill_output(
                            &partial_stdout,
                            MAX_TOOL_OUTPUT_BYTES / 2,
                            effective_policy,
                            &format!("{job_id}_stdout"),
                        ));
                    }
                    if !partial_stderr.trim().is_empty() {
                        msg.push_str("\npartial stderr:\n");
                        msg.push_str(&truncate_or_spill_output(
                            &partial_stderr,
                            MAX_TOOL_OUTPUT_BYTES / 4,
                            effective_policy,
                            &format!("{job_id}_stderr"),
                        ));
                    }
                    return Ok(msg);
                }
            }
        }

        let out = ctx
            .sandbox
            .run(effective_policy, &spec)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format_command_output(
            out.exit_code,
            &out.stdout,
            &out.stderr,
            effective_policy,
        ))
    }
}

fn format_command_output(
    exit_code: i32,
    stdout_raw: &str,
    stderr_raw: &str,
    policy: &SandboxPolicy,
) -> String {
    let stdout = truncate_or_spill_output(stdout_raw, MAX_TOOL_OUTPUT_BYTES, policy, "cmd_stdout");
    let stderr =
        truncate_or_spill_output(stderr_raw, MAX_TOOL_OUTPUT_BYTES / 2, policy, "cmd_stderr");
    if stderr.trim().is_empty() {
        format!("exit_code: {exit_code}\nstdout:\n{stdout}")
    } else {
        format!("exit_code: {exit_code}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    }
}

pub struct JobOutputTool {
    jobs: Arc<JobRegistry>,
}

impl JobOutputTool {
    pub fn new(jobs: Arc<JobRegistry>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobOutputTool {
    fn is_read_only(&self) -> bool {
        true
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "job_output".into(),
            description: "Read incremental stdout/stderr and status from a background job started via `run_command`.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "job_id": { "type": "string", "description": "Background job ID (e.g. 'job-1')" },
                    "wait_secs": { "type": "integer", "description": "Optional max seconds to wait for new output or job exit (0..=120, default 0)" }
                },
                "required": ["job_id"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let job_id = args["job_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing string argument `job_id`".to_string())?;
        let wait_secs = args["wait_secs"].as_u64().unwrap_or(0).min(120);
        let snap = self
            .jobs
            .read_output(job_id, Duration::from_secs(wait_secs))
            .await?;
        Ok(format_job_snapshot(&snap, ctx.policy))
    }
}

pub struct JobListTool {
    jobs: Arc<JobRegistry>,
}

impl JobListTool {
    pub fn new(jobs: Arc<JobRegistry>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobListTool {
    fn is_read_only(&self) -> bool {
        true
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "job_list".into(),
            description: "List active and recently finished background jobs.".into(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    async fn execute(&self, _ctx: &ToolContext<'_>, _args: Value) -> Result<String, String> {
        let items = self.jobs.list();
        if items.is_empty() {
            return Ok("No background jobs.".to_string());
        }
        let lines: Vec<String> = items
            .into_iter()
            .map(|j| {
                let pid = j
                    .pid
                    .map(|p| format!("pid={p}"))
                    .unwrap_or_else(|| "pid=?".to_string());
                format!(
                    "{} [{}, {}s, {pid}, stdout={}B, stderr={}B]: {}",
                    j.id,
                    j.status.label(),
                    j.elapsed_secs,
                    j.stdout_bytes,
                    j.stderr_bytes,
                    j.command
                )
            })
            .collect();
        Ok(lines.join("\n"))
    }
}

pub struct JobKillTool {
    jobs: Arc<JobRegistry>,
}

impl JobKillTool {
    pub fn new(jobs: Arc<JobRegistry>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobKillTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "job_kill".into(),
            description: "Terminate a running background job (and its entire process group) and return any remaining output.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "job_id": { "type": "string", "description": "Background job ID to terminate (e.g. 'job-1')" }
                },
                "required": ["job_id"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let job_id = args["job_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing string argument `job_id`".to_string())?;
        let snap = self.jobs.kill(job_id).await?;
        Ok(format_job_snapshot(&snap, ctx.policy))
    }
}

fn format_job_snapshot(snap: &dive_sandbox::JobOutputSnapshot, policy: &SandboxPolicy) -> String {
    let mut out = format!(
        "job_id: {}\nstatus: {}\nelapsed: {}s\ncommand: {}",
        snap.id,
        snap.status.label(),
        snap.elapsed_secs,
        snap.command
    );
    if !snap.stdout_delta.is_empty() {
        out.push_str("\nstdout:\n");
        out.push_str(&truncate_or_spill_output(
            &snap.stdout_delta,
            MAX_TOOL_OUTPUT_BYTES,
            policy,
            &format!("{}_stdout", snap.id),
        ));
    }
    if !snap.stderr_delta.is_empty() {
        out.push_str("\nstderr:\n");
        out.push_str(&truncate_or_spill_output(
            &snap.stderr_delta,
            MAX_TOOL_OUTPUT_BYTES / 2,
            policy,
            &format!("{}_stderr", snap.id),
        ));
    }
    if snap.stdout_delta.is_empty() && snap.stderr_delta.is_empty() {
        out.push_str("\n(no new output)");
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

pub(crate) fn apply_todo_write_args(items: &mut Vec<TodoItem>, args: &Value) -> Result<(), String> {
    if let Some(arr) = args.get("items").and_then(Value::as_array) {
        let mut parsed = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let content = item["content"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("items[{idx}] missing non-empty string `content`"))?
                .to_string();
            let status = item["status"]
                .as_str()
                .map(str::trim)
                .unwrap_or("pending")
                .to_string();
            if !matches!(status.as_str(), "pending" | "in_progress" | "completed") {
                return Err(format!(
                    "items[{idx}] invalid status `{status}` (expected pending, in_progress, or completed)"
                ));
            }
            let id = item["id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("{}", idx + 1));
            parsed.push(TodoItem {
                id,
                content,
                status,
            });
        }
        *items = parsed;
        return Ok(());
    }

    if let Some(arr) = args.get("updates").and_then(Value::as_array) {
        if items.is_empty() {
            return Err(
                "cannot apply incremental `updates` before a checklist exists; pass `items` first"
                    .into(),
            );
        }
        if arr.is_empty() {
            return Err("`updates` must contain at least one update entry".into());
        }
        let mut next = items.clone();
        for (idx, upd) in arr.iter().enumerate() {
            let status = upd
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(st) = status
                && !matches!(st, "pending" | "in_progress" | "completed")
            {
                return Err(format!(
                    "updates[{idx}] invalid status `{st}` (expected pending, in_progress, or completed)"
                ));
            }
            let new_content = upd
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let target_id = upd
                .get("id")
                .and_then(|v| {
                    v.as_str()
                        .map(str::trim)
                        .map(ToOwned::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .filter(|s| !s.is_empty());

            let pos = if let Some(ref tid) = target_id {
                next.iter().position(|it| it.id == *tid).or_else(|| {
                    tid.parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .filter(|&i| i < next.len())
                })
            } else if let Some(c) = new_content {
                next.iter().position(|it| it.content == c)
            } else {
                None
            };

            let Some(pos) = pos else {
                let valid: Vec<&str> = next.iter().map(|i| i.id.as_str()).collect();
                return Err(format!(
                    "updates[{idx}] could not match item {:?} (valid ids: {})",
                    target_id.as_deref().unwrap_or(""),
                    valid.join(", ")
                ));
            };
            if let Some(st) = status {
                next[pos].status = st.to_string();
            }
            if let Some(c) = new_content
                && target_id.is_some()
            {
                next[pos].content = c.to_string();
            }
        }
        *items = next;
        return Ok(());
    }

    Err("missing array argument `items` (full list) or `updates` (incremental status patch)".into())
}

pub(crate) fn replay_todo_history(events: &[ThreadEvent]) -> Vec<TodoItem> {
    let mut errored_ids: HashSet<&str> = HashSet::new();
    for ev in events {
        if let ThreadEvent::ToolCompleted { result, .. } = ev
            && result.is_error
        {
            errored_ids.insert(result.tool_call_id.as_str());
        }
    }
    let mut items = Vec::new();
    for ev in events {
        if let ThreadEvent::ToolInvoked { call, .. } = ev
            && call.name == "todo_write"
            && !errored_ids.contains(call.id.as_str())
            && let Ok(args) = serde_json::from_str::<Value>(&call.arguments_json)
        {
            let _ = apply_todo_write_args(&mut items, &args);
        }
    }
    items
}

pub(crate) fn format_todo_list(items: &[TodoItem]) -> String {
    let done = items.iter().filter(|i| i.status == "completed").count();
    let active = items.iter().filter(|i| i.status == "in_progress").count();
    let mut lines = vec![format!(
        "Todo list updated ({done}/{} completed, {active} in progress):",
        items.len()
    )];
    for item in items {
        let mark = match item.status.as_str() {
            "completed" => "[x]",
            "in_progress" => "[~]",
            _ => "[ ]",
        };
        lines.push(format!("{mark} ({}) {}", item.id, item.content));
    }
    lines.join("\n")
}

#[derive(Default)]
pub struct TodoWriteTool {
    items_by_thread: Arc<Mutex<HashMap<Option<ThreadId>, Vec<TodoItem>>>>,
}

#[async_trait]
impl Tool for TodoWriteTool {
    fn supports_parallel_batch(&self, _args: &Value) -> bool {
        // Updating the session checklist never touches workspace files and should always run
        // alongside other tools in the same step with zero extra round-trips.
        true
    }

    fn sync_thread_history(&self, thread_id: ThreadId, events: &[ThreadEvent]) {
        let replayed = replay_todo_history(events);
        let mut guard = self
            .items_by_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(Some(thread_id), replayed);
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "todo_write".into(),
            description: "Create or update the structured session checklist. Pass `items` to create or replace the full ordered list, or pass lightweight `updates` (e.g. `{\"updates\":[{\"id\":\"1\",\"status\":\"completed\"},{\"id\":\"2\",\"status\":\"in_progress\"}]}`) to check off milestones without rewriting the entire list. Always call `todo_write` in parallel with your next tool call whenever a milestone completes or focus shifts (zero extra round-trips), and mark all finished items `completed` before your final answer.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "description": "Full ordered list of todo items (use to create or restructure the checklist)",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "Optional stable item identifier (defaults to 1-based index)" },
                                "content": { "type": "string", "description": "Short actionable task description" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"], "description": "Current item status" }
                            },
                            "required": ["content", "status"]
                        }
                    },
                    "updates": {
                        "type": "array",
                        "description": "Lightweight incremental status updates by item `id` (preferred when checking off milestones mid-task)",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "Existing item id (or 1-based index)" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"], "description": "Updated status" },
                                "content": { "type": "string", "description": "Optional updated description" }
                            },
                            "required": ["id", "status"]
                        }
                    }
                }
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<String, String> {
        let mut guard = self
            .items_by_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(ctx.thread_id).or_default();
        apply_todo_write_args(entry, &args)?;
        Ok(format_todo_list(entry))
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
/// concurrently with other read-only tools. Rejects redirection, subshells, backgrounding, and
/// mutators, while permitting `&&` chains of `cd <dir>` and read-only inspection pipelines.
pub(crate) fn is_read_only_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty()
        || trimmed.contains('>')
        || trimmed.contains('<')
        || trimmed.contains(';')
        || trimmed.contains("||")
        || trimmed.contains('`')
        || trimmed.contains("$(")
        || trimmed.contains('\n')
    {
        return false;
    }
    // Reject single `&` (backgrounding) while allowing `&&` (logical AND chaining).
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                i += 2;
                continue;
            }
            return false;
        }
        i += 1;
    }

    // Every `&&`-separated clause must be either `cd <dir>` or a strictly read-only pipe.
    let mut has_non_cd = false;
    for clause in trimmed.split("&&") {
        let clause = clause.trim();
        if clause.is_empty() {
            return false;
        }
        if is_simple_cd(clause) {
            continue;
        }
        if !clause.split('|').all(is_read_only_shell_segment) {
            return false;
        }
        has_non_cd = true;
    }
    has_non_cd
}

fn is_simple_cd(clause: &str) -> bool {
    let mut parts = clause.split_whitespace();
    matches!(parts.next(), Some("cd")) && parts.next().is_some() && parts.next().is_none()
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
        | "printenv" | "echo" | "sort" | "uniq" | "cut" | "sha256sum" | "shasum" | "md5"
        | "lsof" | "ps" | "pgrep" => true,
        "sed" => {
            let args: Vec<&str> = parts.collect();
            let has_quiet = args.iter().any(|&a| a == "-n" || a == "--quiet");
            let has_inplace = args
                .iter()
                .any(|&a| a == "-i" || a.starts_with("-i") || a.starts_with("--in-place"));
            has_quiet && !has_inplace
        }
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
        assert!(is_read_only_shell_command("cd crates && rg foo | head -20"));
        assert!(is_read_only_shell_command("sed -n '1,20p' src/main.rs"));
        assert!(!is_read_only_shell_command("sed -i 's/a/b/' src/main.rs"));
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
    async fn edit_file_tolerates_trailing_whitespace_and_multi_edit_creates_new_file() {
        let dir = std::env::temp_dir().join(format!("dive-edit-ws-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Source has CRLF and trailing spaces on line 2.
        std::fs::write(
            dir.join("src.rs"),
            "fn alpha() {\r\n    let x = 1;   \r\n}\r\n",
        )
        .unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            policy: &policy,
            sandbox: &sandbox,
            thread_id: None,
        };

        // Model passes clean LF without trailing spaces — should match uniquely via fallback.
        let out = EditFileTool
            .execute(
                &ctx,
                json!({
                    "path": "src.rs",
                    "old_string": "fn alpha() {\n    let x = 1;\n}",
                    "new_string": "fn alpha() {\n    let x = 2;\n}"
                }),
            )
            .await
            .unwrap();
        assert!(out.contains("1 replacement(s)"));
        let updated = std::fs::read_to_string(dir.join("src.rs")).unwrap();
        assert!(updated.contains("let x = 2;"));

        // multi_edit creates a brand new file when old_string is empty and edits an existing one.
        let multi_out = MultiEditTool
            .execute(
                &ctx,
                json!({
                    "edits": [
                        {
                            "path": "nested/new_mod.rs",
                            "old_string": "",
                            "new_string": "pub fn created() -> i32 { 7 }\n"
                        },
                        {
                            "path": "src.rs",
                            "old_string": "let x = 2;",
                            "new_string": "let x = 99;"
                        }
                    ]
                }),
            )
            .await
            .unwrap();
        assert!(multi_out.contains("applied 2 replacement(s) across 2 file(s)"));
        assert_eq!(
            std::fs::read_to_string(dir.join("nested/new_mod.rs")).unwrap(),
            "pub fn created() -> i32 { 7 }\n"
        );
        assert!(
            std::fs::read_to_string(dir.join("src.rs"))
                .unwrap()
                .contains("let x = 99;")
        );

        let _ = std::fs::remove_dir_all(&dir);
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
            thread_id: None,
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

        let cmd_err = RunCommandTool::default()
            .execute(&ctx, json!({"program": "echo", "args": ["hi"]}))
            .await
            .unwrap_err();
        assert!(cmd_err.contains("read-only"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn spill_to_file_search_regex_context_and_todo_write_work() {
        let dir = std::env::temp_dir().join(format!("dive-tools-ext-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("sample.rs"),
            "fn alpha() {}\nfn beta_123() {\n    println!(\"hi\");\n}\nfn gamma() {}\n",
        )
        .unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            policy: &policy,
            sandbox: &sandbox,
            thread_id: None,
        };

        // 1. Spill-to-file saves full output under .dive/spill/
        let big = "x".repeat(MAX_TOOL_OUTPUT_BYTES + 2048);
        let truncated = truncate_or_spill_output(&big, MAX_TOOL_OUTPUT_BYTES, &policy, "bigtest");
        assert!(truncated.contains(".dive/spill/bigtest-"));
        let spill_dir = dir.join(".dive").join("spill");
        let entries: Vec<_> = std::fs::read_dir(&spill_dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            std::fs::read_to_string(entries[0].path()).unwrap().len(),
            big.len()
        );

        // 2. search_text supports context_lines and regex (when rg is present)
        let search_ctx = SearchTextTool
            .execute(
                &ctx,
                json!({
                    "query": "beta_123",
                    "context_lines": 1
                }),
            )
            .await
            .unwrap();
        assert!(search_ctx.contains("alpha"));
        assert!(search_ctx.contains("beta_123"));
        assert!(search_ctx.contains("println"));

        // 3. todo_write updates and formats structured checklist
        let todo = TodoWriteTool::default();
        let todo_out = todo
            .execute(
                &ctx,
                json!({
                    "items": [
                        {"id": "1", "content": "Inspect codebase", "status": "completed"},
                        {"id": "2", "content": "Implement feature", "status": "in_progress"},
                        {"id": "3", "content": "Run tests", "status": "pending"}
                    ]
                }),
            )
            .await
            .unwrap();
        assert!(todo_out.contains("1/3 completed, 1 in progress"));
        assert!(todo_out.contains("[x] (1) Inspect codebase"));
        assert!(todo_out.contains("[~] (2) Implement feature"));
        assert!(todo_out.contains("[ ] (3) Run tests"));

        // Incremental `updates` checks off items without rewriting full list
        let patched = todo
            .execute(
                &ctx,
                json!({
                    "updates": [
                        {"id": "2", "status": "completed"},
                        {"id": "3", "status": "in_progress"}
                    ]
                }),
            )
            .await
            .unwrap();
        assert!(patched.contains("2/3 completed, 1 in progress"));
        assert!(patched.contains("[x] (2) Implement feature"));
        assert!(patched.contains("[~] (3) Run tests"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_background_and_job_tools_end_to_end() {
        let dir = std::env::temp_dir().join(format!("dive-tools-jobs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let jobs = Arc::new(JobRegistry::new());
        let run_tool = RunCommandTool::new(jobs.clone());
        let out_tool = JobOutputTool::new(jobs.clone());
        let list_tool = JobListTool::new(jobs.clone());
        let kill_tool = JobKillTool::new(jobs.clone());

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            policy: &policy,
            sandbox: &sandbox,
            thread_id: None,
        };

        let started = run_tool
            .execute(
                &ctx,
                json!({
                    "command": "echo hello-bg; sleep 10",
                    "run_in_background": true
                }),
            )
            .await
            .unwrap();
        assert!(started.contains("job-1"));

        let listed = list_tool.execute(&ctx, json!({})).await.unwrap();
        assert!(listed.contains("job-1"));
        assert!(listed.contains("running"));

        let out = out_tool
            .execute(&ctx, json!({"job_id": "job-1", "wait_secs": 2}))
            .await
            .unwrap();
        assert!(out.contains("hello-bg"));

        let killed = kill_tool
            .execute(&ctx, json!({"job_id": "job-1"}))
            .await
            .unwrap();
        assert!(killed.contains("killed"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_edit_supports_top_level_path_default_and_mismatch_line_hint() {
        let dir = std::env::temp_dir().join(format!("dive-medit-path-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("main.rs"),
            "fn one() -> i32 {\n    let a = 1;\n    a\n}\n\nfn two() -> i32 {\n    let b = 2;\n    b\n}\n",
        )
        .unwrap();
        std::fs::write(dir.join("extra.rs"), "pub const X: i32 = 10;\n").unwrap();

        let policy = SandboxPolicy::strict(dir.clone());
        let sandbox = LocalProcessSandbox;
        let ctx = ToolContext {
            policy: &policy,
            sandbox: &sandbox,
            thread_id: None,
        };

        // Top-level `path` defaults edit items that omit `path`, while per-item `path` overrides.
        let out = MultiEditTool
            .execute(
                &ctx,
                json!({
                    "path": "main.rs",
                    "edits": [
                        { "old_string": "let a = 1;", "new_string": "let a = 100;" },
                        { "old_string": "let b = 2;", "new_string": "let b = 200;" },
                        { "path": "extra.rs", "old_string": "X: i32 = 10;", "new_string": "X: i32 = 20;" }
                    ]
                }),
            )
            .await
            .unwrap();
        assert!(out.contains("applied 3 replacement(s) across 2 file(s)"));
        let main_txt = std::fs::read_to_string(dir.join("main.rs")).unwrap();
        assert!(main_txt.contains("let a = 100;"));
        assert!(main_txt.contains("let b = 200;"));
        assert_eq!(
            std::fs::read_to_string(dir.join("extra.rs")).unwrap(),
            "pub const X: i32 = 20;\n"
        );

        // Mismatched `old_string` includes nearest matching line number & surrounding snippet.
        let err = EditFileTool
            .execute(
                &ctx,
                json!({
                    "path": "main.rs",
                    "old_string": "fn two() -> i32 {\n    let b = 999;\n}",
                    "new_string": "fn two() -> i32 { 0 }"
                }),
            )
            .await
            .unwrap_err();
        assert!(err.contains("nearest match around line 6"), "err={err}");
        assert!(err.contains("7:     let b = 200;"), "err={err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

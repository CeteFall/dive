use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Mention,
    Session,
    File,
    Skill,
    Command,
}

impl TriggerKind {
    pub fn heading(self) -> &'static str {
        match self {
            TriggerKind::Mention => "SESSIONS & FILES",
            TriggerKind::Session => "SESSIONS",
            TriggerKind::File => "FILES",
            TriggerKind::Skill => "SKILLS",
            TriggerKind::Command => "COMMANDS",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTrigger {
    pub kind: TriggerKind,
    pub query: String,
    pub token_start: usize,
}

/// Detect whether the token immediately preceding `cursor` (byte offset) is an active `@`, `$`, or `/` trigger.
pub fn parse_active_trigger_at(text: &str, cursor: usize) -> Option<ActiveTrigger> {
    let mut end = cursor.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let before = &text[..end];
    if before.is_empty() || before.ends_with(char::is_whitespace) {
        return None;
    }
    let token_start = before
        .rfind(char::is_whitespace)
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let token = &before[token_start..];
    let mut chars = token.chars();
    let prefix = chars.next()?;
    let query = chars.as_str().to_string();

    match prefix {
        '@' | '＠' => Some(ActiveTrigger {
            kind: TriggerKind::Mention,
            query,
            token_start,
        }),
        '$' | '＄' => Some(ActiveTrigger {
            kind: TriggerKind::Skill,
            query,
            token_start,
        }),
        '/' | '／' => {
            if before[..token_start].trim().is_empty()
                || query.is_empty()
                || SlashCommand::matches_any(&query)
            {
                Some(ActiveTrigger {
                    kind: TriggerKind::Command,
                    query,
                    token_start,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Detect whether the trailing token of the composer input is an active `@`, `$`, or `/` trigger.
#[cfg(test)]
pub fn parse_active_trigger(text: &str) -> Option<ActiveTrigger> {
    parse_active_trigger_at(text, text.len())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub instruction: String,
    pub is_custom: bool,
}

pub fn builtin_skills() -> Vec<SkillEntry> {
    vec![
        SkillEntry {
            name: "review".into(),
            description: "Review changes or files for bugs, edge cases & regressions".into(),
            instruction: "Perform a rigorous code review focusing on correctness, edge cases, security boundaries, and regressions. Cite exact file paths and lines.".into(),
            is_custom: false,
        },
        SkillEntry {
            name: "explain".into(),
            description: "Explain architecture, data flow & key trade-offs clearly".into(),
            instruction: "Explain how the referenced code or subsystem works concisely, covering control flow, invariants, and trade-offs.".into(),
            is_custom: false,
        },
        SkillEntry {
            name: "test".into(),
            description: "Write targeted unit & integration tests and verify them".into(),
            instruction: "Design and add focused, deterministic unit/integration tests covering happy paths and edge cases, then run the test suite to verify.".into(),
            is_custom: false,
        },
        SkillEntry {
            name: "refactor".into(),
            description: "Simplify and clean up structure without changing behavior".into(),
            instruction: "Refactor the target code for clarity and maintainability while strictly preserving existing behavior and verifying tests pass.".into(),
            is_custom: false,
        },
        SkillEntry {
            name: "debug".into(),
            description: "Diagnose root cause systematically before proposing a fix".into(),
            instruction: "Investigate symptoms systematically, inspect logs/code to isolate the root cause before editing, and verify the fix.".into(),
            is_custom: false,
        },
        SkillEntry {
            name: "commit".into(),
            description: "Summarize current diff into a clean conventional commit".into(),
            instruction: "Inspect the current git diff and produce a concise, accurate Conventional Commits message summarizing the changes.".into(),
            is_custom: false,
        },
    ]
}

fn parse_skill_markdown(dir_name: &str, raw: &str) -> SkillEntry {
    let mut name = dir_name.to_string();
    let mut description = String::new();
    let mut body = raw.trim();

    if let Some(rest) = body.strip_prefix("---")
        && let Some(end_idx) = rest.find("\n---")
    {
        let fm = &rest[..end_idx];
        for line in fm.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if k == "name" && !v.is_empty() {
                    name = v.to_string();
                } else if k == "description" && !v.is_empty() {
                    description = v.to_string();
                }
            }
        }
        body = rest[end_idx + 4..].trim();
    }

    if description.is_empty() {
        description = body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.trim_start_matches('#').trim().to_string())
            .unwrap_or_else(|| "Workspace skill".into());
    }

    let clipped_instruction: String = body.chars().take(1800).collect();
    SkillEntry {
        name,
        description,
        instruction: clipped_instruction,
        is_custom: true,
    }
}

/// Discover custom `SKILL.md` skills from project `.dive/skills`, `.agents/skills`, and `~/.dive/skills`,
/// merged with Dive's built-in engineering skills.
pub fn discover_skills(project_root: Option<&Path>) -> Vec<SkillEntry> {
    let mut search_roots: Vec<PathBuf> = Vec::new();
    if let Some(root) = project_root {
        search_roots.push(root.join(".dive").join("skills"));
        search_roots.push(root.join(".agents").join("skills"));
    }
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        search_roots.push(h.join(".dive").join("skills"));
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for dir in search_roots {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let skill_file = path.join("SKILL.md");
            if let Ok(raw) = std::fs::read_to_string(&skill_file) {
                let fallback_name = entry.file_name().to_string_lossy().into_owned();
                let parsed = parse_skill_markdown(&fallback_name, &raw);
                if seen.insert(parsed.name.to_ascii_lowercase()) {
                    out.push(parsed);
                }
            }
        }
    }

    for skill in builtin_skills() {
        if seen.insert(skill.name.to_ascii_lowercase()) {
            out.push(skill);
        }
    }
    out
}

/// Expand any `$skill` tokens found in a submitted prompt into concise skill guidance context.
pub fn expand_skills_in_prompt(prompt: &str, skills: &[SkillEntry]) -> String {
    let mut matched: Vec<&SkillEntry> = Vec::new();
    let mut seen = HashSet::new();
    for token in prompt.split_whitespace() {
        if let Some(rest) = token.strip_prefix('$') {
            let cleaned =
                rest.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
            if !cleaned.is_empty()
                && let Some(skill) = skills.iter().find(|s| s.name.eq_ignore_ascii_case(cleaned))
                && seen.insert(skill.name.to_ascii_lowercase())
            {
                matched.push(skill);
            }
        }
    }
    if matched.is_empty() {
        return prompt.to_string();
    }
    let mut out = prompt.to_string();
    for s in matched {
        out.push_str(&format!("\n\n[Skill ${}: {}]", s.name, s.instruction));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCommand {
    New,
    Clear,
    Model,
    Effort,
    Sandbox,
    Terminal,
    Changes,
    Settings,
    Title,
    Compact,
    Swarm,
}

impl SlashCommand {
    pub const ALL: [SlashCommand; 11] = [
        SlashCommand::New,
        SlashCommand::Clear,
        SlashCommand::Model,
        SlashCommand::Effort,
        SlashCommand::Sandbox,
        SlashCommand::Terminal,
        SlashCommand::Changes,
        SlashCommand::Settings,
        SlashCommand::Title,
        SlashCommand::Compact,
        SlashCommand::Swarm,
    ];

    pub fn name(self) -> &'static str {
        match self {
            SlashCommand::New => "new",
            SlashCommand::Clear => "clear",
            SlashCommand::Model => "model",
            SlashCommand::Effort => "effort",
            SlashCommand::Sandbox => "sandbox",
            SlashCommand::Terminal => "terminal",
            SlashCommand::Changes => "changes",
            SlashCommand::Settings => "settings",
            SlashCommand::Title => "title",
            SlashCommand::Compact => "compact",
            SlashCommand::Swarm => "swarm",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            SlashCommand::New => "Start a fresh session",
            SlashCommand::Clear => "Clear composer and start a new session",
            SlashCommand::Model => "Switch model, provider & reasoning effort",
            SlashCommand::Effort => "Adjust reasoning effort level",
            SlashCommand::Sandbox => "Switch execution sandbox mode",
            SlashCommand::Terminal => "Toggle bottom terminal panel",
            SlashCommand::Changes => "Toggle right Git changes panel",
            SlashCommand::Settings => "Open Settings modal",
            SlashCommand::Title => "Auto-generate title for current session",
            SlashCommand::Compact => "Ask assistant to summarize current context",
            SlashCommand::Swarm => "Coordinate parallel subagents for a task (/swarm <task>)",
        }
    }

    /// Commands that accept a task prompt after the command name stay in the composer on accept.
    pub fn takes_arguments(self) -> bool {
        matches!(self, SlashCommand::Swarm)
    }

    pub fn matches_any(query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        if query.contains('/') || query.contains('／') {
            return false;
        }
        let q = query.to_lowercase();
        Self::ALL
            .into_iter()
            .any(|c| c.name().contains(&q) || c.description().to_ascii_lowercase().contains(&q))
    }

    pub fn parse_exact(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let rest = trimmed
            .strip_prefix('/')
            .or_else(|| trimmed.strip_prefix('／'))?;
        if rest.contains(char::is_whitespace) {
            return None;
        }
        Self::ALL
            .into_iter()
            .find(|cmd| cmd.name().eq_ignore_ascii_case(rest))
    }
}

/// Fast, bounded recursive collector for project relative file paths (skipping build/VCS dirs).
pub fn collect_project_files(root: &Path) -> Vec<String> {
    const MAX_FILES: usize = 2500;
    const IGNORED_DIRS: [&str; 9] = [
        ".git",
        "target",
        "node_modules",
        ".dive",
        "dist",
        "build",
        ".next",
        "__pycache__",
        ".venv",
    ];

    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !IGNORED_DIRS.iter().any(|&ig| ig == file_name) {
                    stack.push(path);
                }
            } else if path.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().into_owned());
                if out.len() >= MAX_FILES {
                    out.sort();
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

#[derive(Debug, Clone)]
pub struct SessionCandidateInput {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub badge_text: String,
    pub badge_bg: u32,
    pub badge_fg: u32,
    pub same_project: bool,
    pub archived: bool,
}

#[derive(Debug, Clone)]
pub struct SessionRefMeta {
    pub raw_token: String,
    pub title: String,
    pub badge_text: String,
    pub badge_bg: u32,
    pub badge_fg: u32,
}

#[derive(Debug, Clone)]
pub struct CompletionCandidate {
    pub kind: TriggerKind,
    pub label: String,
    pub detail: String,
    pub insert_text: String,
    pub slash_cmd: Option<SlashCommand>,
    pub session_ref: Option<SessionRefMeta>,
}

/// Find every `@session:<hex_prefix_or_uuid>` occurrence in `text` with its exact byte range.
pub fn find_session_ref_spans(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut out = Vec::new();
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = b"@session:";
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let start = i + needle.len();
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_hexdigit() || bytes[end] == b'-')
                && end - start < 36
            {
                end += 1;
            }
            let raw = lower[start..end].trim_end_matches('-');
            if raw.len() >= 6 {
                let trimmed_end = start + raw.len();
                out.push((i..trimmed_end, raw.to_string()));
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

pub fn build_candidates(
    trigger: &ActiveTrigger,
    files: &[String],
    sessions: &[SessionCandidateInput],
    skills: &[SkillEntry],
) -> Vec<CompletionCandidate> {
    let q = trigger.query.to_lowercase();
    match trigger.kind {
        TriggerKind::Mention | TriggerKind::Session | TriggerKind::File => {
            let (sessions_only, session_q) = if let Some(rest) = q.strip_prefix("session:") {
                (true, rest)
            } else {
                (false, q.as_str())
            };

            let mut matched_sessions: Vec<(u8, usize, &SessionCandidateInput)> = sessions
                .iter()
                .enumerate()
                .filter_map(|(idx, s)| {
                    let title_lower = s.title.to_lowercase();
                    let id_lower = s.id.to_ascii_lowercase();
                    if session_q.is_empty() {
                        let rank = if s.same_project && !s.archived {
                            0
                        } else if !s.archived {
                            1
                        } else {
                            2
                        };
                        Some((rank, idx, s))
                    } else if id_lower.starts_with(session_q) || title_lower.starts_with(session_q)
                    {
                        Some((0, idx, s))
                    } else if title_lower.contains(session_q) || id_lower.contains(session_q) {
                        Some((if s.archived { 2 } else { 1 }, idx, s))
                    } else {
                        None
                    }
                })
                .collect();
            matched_sessions.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

            let mut matched_files: Vec<(u8, &String)> = if sessions_only {
                Vec::new()
            } else {
                files
                    .iter()
                    .filter_map(|path| {
                        let lower = path.to_ascii_lowercase();
                        let basename = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
                        if q.is_empty() {
                            Some((2, path))
                        } else if basename.starts_with(&q) {
                            Some((0, path))
                        } else if lower.contains(&q) {
                            Some((1, path))
                        } else {
                            None
                        }
                    })
                    .collect()
            };
            matched_files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.len().cmp(&b.1.len())));

            let session_limit = if sessions_only || matched_files.is_empty() {
                12
            } else {
                5
            };
            let file_limit = if matched_sessions.is_empty() { 20 } else { 15 };

            let mut out = Vec::with_capacity(session_limit + file_limit);
            for (_, _, s) in matched_sessions.into_iter().take(session_limit) {
                let short_id = &s.id[..s.id.len().min(8)];
                let raw_token = format!("@session:{short_id}");
                out.push(CompletionCandidate {
                    kind: TriggerKind::Session,
                    label: s.title.clone(),
                    detail: s.detail.clone(),
                    insert_text: format!("{raw_token} "),
                    slash_cmd: None,
                    session_ref: Some(SessionRefMeta {
                        raw_token,
                        title: s.title.clone(),
                        badge_text: s.badge_text.clone(),
                        badge_bg: s.badge_bg,
                        badge_fg: s.badge_fg,
                    }),
                });
            }
            for (_, path) in matched_files.into_iter().take(file_limit) {
                let (dir, file) = match path.rsplit_once('/') {
                    Some((d, f)) => (d.to_string(), f.to_string()),
                    None => (String::new(), path.clone()),
                };
                out.push(CompletionCandidate {
                    kind: TriggerKind::File,
                    label: file,
                    detail: dir,
                    insert_text: format!("@{path} "),
                    slash_cmd: None,
                    session_ref: None,
                });
            }
            out
        }
        TriggerKind::Skill => skills
            .iter()
            .filter(|s| {
                q.is_empty()
                    || s.name.to_ascii_lowercase().contains(&q)
                    || s.description.to_ascii_lowercase().contains(&q)
            })
            .take(10)
            .map(|s| CompletionCandidate {
                kind: TriggerKind::Skill,
                label: format!("${}", s.name),
                detail: s.description.clone(),
                insert_text: format!("${} ", s.name),
                slash_cmd: None,
                session_ref: None,
            })
            .collect(),
        TriggerKind::Command => SlashCommand::ALL
            .into_iter()
            .filter(|c| {
                q.is_empty()
                    || c.name().contains(&q)
                    || c.description().to_ascii_lowercase().contains(&q)
            })
            .take(16)
            .map(|c| CompletionCandidate {
                kind: TriggerKind::Command,
                label: format!("/{}", c.name()),
                detail: c.description().into(),
                insert_text: if c.takes_arguments() {
                    format!("/{} ", c.name())
                } else {
                    format!("/{}", c.name())
                },
                slash_cmd: Some(c),
                session_ref: None,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_skill_and_slash_triggers() {
        let f = parse_active_trigger("check @crates/dive").unwrap();
        assert_eq!(f.kind, TriggerKind::Mention);
        assert_eq!(f.query, "crates/dive");
        assert_eq!(f.token_start, 6);

        let s = parse_active_trigger("please $rev").unwrap();
        assert_eq!(s.kind, TriggerKind::Skill);
        assert_eq!(s.query, "rev");

        let c = parse_active_trigger("/term").unwrap();
        assert_eq!(c.kind, TriggerKind::Command);
        assert_eq!(c.query, "term");

        // `/swarm` appears in slash autocomplete, takes arguments, and inserts trailing space.
        let all_cmds = build_candidates(&parse_active_trigger("/").unwrap(), &[], &[], &[]);
        let swarm = all_cmds
            .iter()
            .find(|cand| cand.slash_cmd == Some(SlashCommand::Swarm))
            .expect("/swarm should appear in slash candidates");
        assert_eq!(swarm.label, "/swarm");
        assert_eq!(swarm.insert_text, "/swarm ");
        assert!(SlashCommand::Swarm.takes_arguments());
        assert_eq!(
            SlashCommand::parse_exact("/swarm"),
            Some(SlashCommand::Swarm)
        );
        assert_eq!(SlashCommand::parse_exact("/swarm build auth"), None);

        // Mid-sentence standalone `/` after whitespace triggers command autocomplete when empty or matching a command.
        let trailing_slash = parse_active_trigger("你需要一直干活直到目标实现为止。 /").unwrap();
        assert_eq!(trailing_slash.kind, TriggerKind::Command);
        assert_eq!(trailing_slash.query, "");
        let trailing_swarm = parse_active_trigger("你需要一直干活直到目标实现为止。 /sw").unwrap();
        assert_eq!(trailing_swarm.kind, TriggerKind::Command);
        assert_eq!(trailing_swarm.query, "sw");
        // Mid-sentence filesystem paths do not trigger command autocomplete.
        assert!(parse_active_trigger("check /etc/hosts").is_none());
        assert!(parse_active_trigger("check /tmp").is_none());
        // Mid-sentence slash inside a word is not a slash command trigger.
        assert!(parse_active_trigger("path a/b").is_none());
        // Trailing space closes trigger.
        assert!(parse_active_trigger("@Cargo.toml ").is_none());

        // Cursor-aware trigger detection works even when text exists after the caret.
        let mid_cmd = parse_active_trigger_at("/fix this bug", 1).unwrap();
        assert_eq!(mid_cmd.kind, TriggerKind::Command);
        assert_eq!(mid_cmd.query, "");
        assert_eq!(mid_cmd.token_start, 0);

        let mid_query = parse_active_trigger_at("/sw build auth", 3).unwrap();
        assert_eq!(mid_query.kind, TriggerKind::Command);
        assert_eq!(mid_query.query, "sw");
        assert_eq!(mid_query.token_start, 0);

        // Fullwidth IME slash/at/dollar triggers are recognized.
        let fw_cmd = parse_active_trigger("／").unwrap();
        assert_eq!(fw_cmd.kind, TriggerKind::Command);
        assert_eq!(fw_cmd.query, "");
        assert_eq!(
            SlashCommand::parse_exact("／swarm"),
            Some(SlashCommand::Swarm)
        );
        let fw_at = parse_active_trigger("看 ＠Cargo").unwrap();
        assert_eq!(fw_at.kind, TriggerKind::Mention);
        assert_eq!(fw_at.query, "Cargo");

        // Session candidates match by Chinese title or UUID prefix and carry inline badge metadata.
        let sessions = vec![SessionCandidateInput {
            id: "51e58571-5192-4b0b-918b-bbb821395e7f".into(),
            title: "Harness compact 上下文分析".into(),
            detail: "dive · 51e58571".into(),
            badge_text: "DE".into(),
            badge_bg: 0x3a3216,
            badge_fg: 0xfacc15,
            same_project: true,
            archived: false,
        }];
        let files = vec!["crates/dive-harness/src/context.rs".into()];
        let trig = parse_active_trigger("看看 @compact").unwrap();
        let cands = build_candidates(&trig, &files, &sessions, &[]);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].kind, TriggerKind::Session);
        assert_eq!(
            cands[0].session_ref.as_ref().unwrap().raw_token,
            "@session:51e58571"
        );

        let spans = find_session_ref_spans("帮我看@session:51e58571和 @session:04687d8a-49e7");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].1, "51e58571");
        assert_eq!(spans[1].1, "04687d8a-49e7");
    }

    #[test]
    fn discovers_workspace_skill_md_and_expands_prompt() {
        let dir = std::env::temp_dir().join(format!("dive-skill-{}", uuid::Uuid::new_v4()));
        let skill_dir = dir.join(".dive").join("skills").join("perf");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: perf\ndescription: Profile hot paths\n---\nMeasure allocations before optimizing.\n",
        )
        .unwrap();

        let skills = discover_skills(Some(&dir));
        assert!(skills.iter().any(|s| s.name == "perf" && s.is_custom));
        let expanded = expand_skills_in_prompt("Check $perf on parser", &skills);
        assert!(expanded.contains("Measure allocations before optimizing."));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

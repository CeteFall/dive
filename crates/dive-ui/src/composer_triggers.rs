use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    File,
    Skill,
    Command,
}

impl TriggerKind {
    pub fn heading(self) -> &'static str {
        match self {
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

/// Detect whether the trailing token of the composer input is an active `@`, `$`, or `/` trigger.
pub fn parse_active_trigger(text: &str) -> Option<ActiveTrigger> {
    if text.is_empty() || text.ends_with(char::is_whitespace) {
        return None;
    }
    let token_start = text
        .rfind(char::is_whitespace)
        .map(|i| i + text[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let token = &text[token_start..];
    let mut chars = token.chars();
    let prefix = chars.next()?;
    let query = chars.as_str().to_string();

    match prefix {
        '@' => Some(ActiveTrigger {
            kind: TriggerKind::File,
            query,
            token_start,
        }),
        '$' => Some(ActiveTrigger {
            kind: TriggerKind::Skill,
            query,
            token_start,
        }),
        '/' if text[..token_start].trim().is_empty() => Some(ActiveTrigger {
            kind: TriggerKind::Command,
            query,
            token_start,
        }),
        _ => None,
    }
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

    if let Some(rest) = body.strip_prefix("---") {
        if let Some(end_idx) = rest.find("\n---") {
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
            let cleaned = rest.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
            if !cleaned.is_empty() {
                if let Some(skill) = skills
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(cleaned))
                {
                    if seen.insert(skill.name.to_ascii_lowercase()) {
                        matched.push(skill);
                    }
                }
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
}

impl SlashCommand {
    pub const ALL: [SlashCommand; 10] = [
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
        }
    }

    pub fn parse_exact(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let rest = trimmed.strip_prefix('/')?;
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
            } else if path.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().into_owned());
                    if out.len() >= MAX_FILES {
                        out.sort();
                        return out;
                    }
                }
            }
        }
    }
    out.sort();
    out
}

#[derive(Debug, Clone)]
pub struct CompletionCandidate {
    pub kind: TriggerKind,
    pub label: String,
    pub detail: String,
    pub insert_text: String,
    pub slash_cmd: Option<SlashCommand>,
}

pub fn build_candidates(
    trigger: &ActiveTrigger,
    files: &[String],
    skills: &[SkillEntry],
) -> Vec<CompletionCandidate> {
    let q = trigger.query.to_ascii_lowercase();
    match trigger.kind {
        TriggerKind::File => {
            let mut scored: Vec<(u8, &String)> = files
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
                .collect();
            scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.len().cmp(&b.1.len())));
            scored
                .into_iter()
                .take(10)
                .map(|(_, path)| {
                    let (dir, file) = match path.rsplit_once('/') {
                        Some((d, f)) => (d.to_string(), f.to_string()),
                        None => (String::new(), path.clone()),
                    };
                    CompletionCandidate {
                        kind: TriggerKind::File,
                        label: file,
                        detail: dir,
                        insert_text: format!("@{path} "),
                        slash_cmd: None,
                    }
                })
                .collect()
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
            })
            .collect(),
        TriggerKind::Command => SlashCommand::ALL
            .into_iter()
            .filter(|c| {
                q.is_empty()
                    || c.name().contains(&q)
                    || c.description().to_ascii_lowercase().contains(&q)
            })
            .take(10)
            .map(|c| CompletionCandidate {
                kind: TriggerKind::Command,
                label: format!("/{}", c.name()),
                detail: c.description().into(),
                insert_text: format!("/{}", c.name()),
                slash_cmd: Some(c),
            })
            .collect(),
    }
}

pub fn apply_completion(text: &str, token_start: usize, insert_text: &str) -> String {
    let prefix = &text[..token_start.min(text.len())];
    format!("{prefix}{insert_text}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_skill_and_slash_triggers() {
        let f = parse_active_trigger("check @crates/dive").unwrap();
        assert_eq!(f.kind, TriggerKind::File);
        assert_eq!(f.query, "crates/dive");
        assert_eq!(f.token_start, 6);

        let s = parse_active_trigger("please $rev").unwrap();
        assert_eq!(s.kind, TriggerKind::Skill);
        assert_eq!(s.query, "rev");

        let c = parse_active_trigger("/term").unwrap();
        assert_eq!(c.kind, TriggerKind::Command);
        assert_eq!(c.query, "term");

        // Mid-sentence slash is not a slash command trigger.
        assert!(parse_active_trigger("path a/b").is_none());
        // Trailing space closes trigger.
        assert!(parse_active_trigger("@Cargo.toml ").is_none());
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

use base64::Engine as _;
use chrono::{DateTime, Local, Utc};
use dive_proto::{
    FileAttachment, ImageAttachment, ProjectEntry, ProviderCategory, ProviderProfile,
    ProviderProtocol, ReasoningEffort, RuntimeSettingsSnapshot, SandboxMode, SubagentActivity,
    SubagentRunStatus, ThreadEvent, ThreadId, ThreadSummary, TokenUsage, ToolCall, ToolResult,
    TurnStreamChunk, WhaleId, find_provider_preset,
};
use gpui::{Image, ImageFormat};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

pub const SIDEBAR_FULL_WIDTH: f32 = 252.0;
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_PENDING_IMAGES: usize = 8;
pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_PENDING_FILES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Appearance,
    Keybindings,
    Environments,
    Providers,
    Execution,
    Mesh,
    Access,
}

impl SettingsTab {
    pub fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Keybindings => "Keybindings",
            Self::Environments => "Environments & Routes",
            Self::Providers => "Providers",
            Self::Execution => "Execution",
            Self::Mesh => "Ocean Mesh",
            Self::Access => "Access & Approvals",
        }
    }

    pub fn is_server_scoped(self) -> bool {
        matches!(
            self,
            Self::Providers | Self::Execution | Self::Mesh | Self::Access
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectServerMode {
    #[default]
    SshAutoSetup,
    RemoteLink,
}

impl ConnectServerMode {
    pub const ALL: [Self; 2] = [Self::SshAutoSetup, Self::RemoteLink];

    pub fn label(self) -> &'static str {
        match self {
            Self::SshAutoSetup => "SSH",
            Self::RemoteLink => "Remote link",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::SshAutoSetup => "Use local SSH config & keys. Sets up Dive automatically.",
            Self::RemoteLink => "Enter a server address or dive-env:// pairing link.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteKindChoice {
    #[default]
    Tcp,
    SshTunnel,
    OceanP2p,
}

impl RouteKindChoice {
    pub const ALL: [Self; 3] = [Self::Tcp, Self::SshTunnel, Self::OceanP2p];

    pub fn label(self) -> &'static str {
        match self {
            Self::Tcp => "TCP Direct",
            Self::SshTunnel => "SSH Tunnel",
            Self::OceanP2p => "Ocean P2P",
        }
    }

    pub fn default_route_label(self) -> &'static str {
        match self {
            Self::Tcp => "Direct",
            Self::SshTunnel => "SSH Tunnel",
            Self::OceanP2p => "Ocean P2P",
        }
    }

    pub fn address_placeholder(self) -> &'static str {
        match self {
            Self::Tcp => "host:7420 (e.g. 192.168.1.50:7420 or 100.88.1.5:7420)",
            Self::SshTunnel => "user@host (e.g. ubuntu@gpu.example.com)",
            Self::OceanP2p => "Remote WhaleId (64-char hex)",
        }
    }

    pub fn extra_placeholder(self) -> &'static str {
        match self {
            Self::Tcp => "",
            Self::SshTunnel => "Remote port (default 7420)",
            Self::OceanP2p => "Island URLs (optional, comma-separated)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageStyle {
    Standard,
    Subtle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarViewMode {
    Projects,
    Settled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionDockTab {
    Plan,
    Subagent(ThreadId),
}

#[derive(Debug, Clone)]
pub enum NewSessionItem {
    Project {
        env_id: String,
        env_label: String,
        project: ProjectEntry,
        pinned: bool,
        is_current: bool,
        shortcut_digit: Option<u8>,
    },
    NoProject {
        env_id: String,
        env_label: String,
        is_remote: bool,
        is_current: bool,
    },
    AddFolder {
        env_id: String,
        env_label: String,
        is_remote: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidePanelTab {
    Browser,
    Changes,
    Activity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPopover {
    ProviderModel,
    Sandbox,
    Worktree,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DraftWorktreeTarget {
    /// Run directly inside the active project's primary checkout.
    #[default]
    Local,
    /// Atomically create a fresh Dive-managed isolated Git worktree when starting the session.
    NewWorktree { base_ref: Option<String> },
    /// Bind the new session directly to an existing linked Git worktree.
    ExistingWorktree {
        path: String,
        branch: Option<String>,
        managed: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ModelPickerTab {
    Favorites,
    #[default]
    All,
    Provider(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProviderAddMode {
    #[default]
    Preset,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProviderAutosaveState {
    #[default]
    Idle,
    Saving,
    Saved,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderPresetFilter {
    All,
    Cloud,
    Gateway,
    Local,
    Acp,
}

impl ProviderPresetFilter {
    pub const ALL: [Self; 5] = [Self::All, Self::Cloud, Self::Gateway, Self::Local, Self::Acp];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Cloud => "Cloud",
            Self::Gateway => "Gateways",
            Self::Local => "Local",
            Self::Acp => "ACP",
        }
    }

    pub fn matches(self, category: ProviderCategory) -> bool {
        match self {
            Self::All => true,
            Self::Cloud => category == ProviderCategory::Cloud,
            Self::Gateway => category == ProviderCategory::Gateway,
            Self::Local => category == ProviderCategory::Local,
            Self::Acp => category == ProviderCategory::Acp,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitChangedFile {
    pub status: String,
    pub path: String,
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone)]
pub struct WorkspacePrInfo {
    pub number: u64,
    pub title: String,
    pub badge: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct WorkspaceInfo {
    pub host_name: String,
    pub loaded_root: Option<PathBuf>,
    pub branch: Option<String>,
    pub pr: Option<WorkspacePrInfo>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub changed_files: usize,
    pub editors: Vec<(&'static str, &'static str)>,
    pub selected_editor: usize,
    pub scripts: Vec<(String, String)>,
}

impl WorkspaceInfo {
    pub fn initial() -> Self {
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Local".into());
        let candidates = [
            ("VS Code", "Visual Studio Code"),
            ("Cursor", "Cursor"),
            ("Zed", "Zed"),
            ("Antigravity", "Antigravity"),
            ("Windsurf", "Windsurf"),
        ];
        let mut editors: Vec<(&'static str, &'static str)> = candidates
            .into_iter()
            .filter(|(_, app)| Path::new(&format!("/Applications/{app}.app")).exists())
            .collect();
        if editors.is_empty() {
            editors.push(("Finder", "Finder"));
        }
        Self {
            host_name: host,
            loaded_root: None,
            branch: None,
            pr: None,
            added_lines: 0,
            removed_lines: 0,
            changed_files: 0,
            editors,
            selected_editor: 0,
            scripts: Vec::new(),
        }
    }

    pub fn resolve_host_name() -> String {
        std::process::Command::new("scutil")
            .args(["--get", "ComputerName"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::process::Command::new("hostname")
                    .arg("-s")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "Local Machine".into())
    }

    pub fn current_editor(&self) -> (&'static str, &'static str) {
        self.editors
            .get(self.selected_editor)
            .copied()
            .unwrap_or(("Finder", "Finder"))
    }
}

pub fn detect_project_scripts(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(raw) = std::fs::read_to_string(root.join("package.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(obj) = val.get("scripts").and_then(|s| s.as_object())
    {
        for (name, _) in obj.iter().take(6) {
            out.push((name.clone(), format!("npm run {name}")));
        }
    }
    if root.join("Cargo.toml").exists() {
        out.push(("cargo build".into(), "cargo build --workspace".into()));
        out.push(("cargo test".into(), "cargo test --workspace".into()));
    }
    if let Ok(raw) = std::fs::read_to_string(root.join("Makefile")) {
        for line in raw.lines() {
            if let Some((target, _)) = line.split_once(':') {
                let t = target.trim();
                if !t.is_empty()
                    && !t.starts_with('.')
                    && !t.contains(char::is_whitespace)
                    && !t.contains('=')
                    && out.len() < 8
                {
                    out.push((format!("make {t}"), format!("make {t}")));
                }
            }
        }
    }
    out.truncate(8);
    out
}

pub struct PendingImage {
    pub id: u64,
    pub attachment: ImageAttachment,
    pub preview: Arc<Image>,
}

pub struct PendingFile {
    pub id: u64,
    pub attachment: FileAttachment,
}

pub struct LiveToolEntry {
    pub call: ToolCall,
    pub result: Option<ToolResult>,
}

/// Chronological entry inside a live working stack (interleaved thinking bursts & tool calls).
pub enum LiveWorkEntry {
    Thinking { id: usize, text: String },
    Tool { id: usize, tool_idx: usize },
}

pub struct ActiveStreamState {
    pub thread_id: ThreadId,
    pub started_at: Instant,
    pub reasoning_full: String,
    pub reasoning_shown_chars: usize,
    pub content_full: String,
    pub content_shown_chars: usize,
    pub step_briefs: Vec<String>,
    pub live_tools: Vec<LiveToolEntry>,
    pub live_entries: Vec<LiveWorkEntry>,
    pub live_subagents: Vec<SubagentActivity>,
    pub live_handoff: Option<dive_proto::ContextHandoffNotice>,
    pub next_live_entry_id: usize,
    pub live_work_expanded: bool,
    pub expanded_live_entries: HashSet<usize>,
    pub reasoning_expanded: bool,
    pub steps: usize,
    pub live_usage: TokenUsage,
    pub live_context_tokens: u64,
    pub streamed_chars: usize,
    pub rx: mpsc::Receiver<TurnStreamChunk>,
}

impl ActiveStreamState {
    fn append_live_thinking(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(LiveWorkEntry::Thinking { text, .. }) = self.live_entries.last_mut() {
            text.push_str(delta);
        } else {
            let id = self.next_live_entry_id;
            self.next_live_entry_id += 1;
            self.live_entries.push(LiveWorkEntry::Thinking {
                id,
                text: delta.to_string(),
            });
        }
    }

    pub fn drain_and_advance(&mut self) -> (bool, Option<ThreadSummary>, bool) {
        let mut changed = false;
        let mut title_updated = None;
        let mut title_generating = false;

        while let Ok(chunk) = self.rx.try_recv() {
            changed = true;
            match chunk {
                TurnStreamChunk::StepStarted { step } => {
                    self.steps = self.steps.max(step + 1);
                    if step > 0
                        && !self.reasoning_full.is_empty()
                        && !self.reasoning_full.ends_with("\n\n")
                    {
                        self.reasoning_full.push_str("\n\n");
                    }
                }
                TurnStreamChunk::ReasoningDelta(d) => {
                    self.streamed_chars += d.chars().count();
                    self.reasoning_full.push_str(&d);
                    self.append_live_thinking(&d);
                }
                TurnStreamChunk::ContentDelta(d) => {
                    self.streamed_chars += d.chars().count();
                    self.content_full.push_str(&d);
                }
                TurnStreamChunk::ToolInvoked(call) => {
                    // Intermediate assistant text emitted before tool calls is a step brief, not final answer.
                    let pending = self.content_full.trim().to_string();
                    if !pending.is_empty() {
                        self.step_briefs.push(pending.clone());
                        if !matches!(
                            self.live_entries.last(),
                            Some(LiveWorkEntry::Thinking { .. })
                        ) {
                            self.append_live_thinking(&pending);
                        }
                    }
                    self.content_full.clear();
                    self.content_shown_chars = 0;
                    let tool_idx = self.live_tools.len();
                    self.live_tools.push(LiveToolEntry { call, result: None });
                    let id = self.next_live_entry_id;
                    self.next_live_entry_id += 1;
                    self.live_entries.push(LiveWorkEntry::Tool { id, tool_idx });
                }
                TurnStreamChunk::ToolCompleted(res) => {
                    if let Some(entry) = self
                        .live_tools
                        .iter_mut()
                        .rev()
                        .find(|t| t.call.id == res.tool_call_id && t.result.is_none())
                    {
                        entry.result = Some(res);
                    }
                }
                TurnStreamChunk::Usage(u) => {
                    self.live_usage.prompt_tokens += u.prompt_tokens;
                    self.live_usage.completion_tokens += u.completion_tokens;
                    self.live_usage.cache_hit_tokens += u.cache_hit_tokens;
                    self.live_usage.duration_ms += u.duration_ms;
                    if u.prompt_tokens + u.completion_tokens > 0 {
                        self.live_context_tokens = u.prompt_tokens + u.completion_tokens;
                    }
                }
                TurnStreamChunk::SubagentUpdated(act) => {
                    if let Some(slot) = self
                        .live_subagents
                        .iter_mut()
                        .find(|s| s.subagent_id == act.subagent_id)
                    {
                        *slot = act;
                    } else {
                        self.live_subagents.push(act);
                    }
                }
                TurnStreamChunk::ContextHandoff(notice) => {
                    self.live_handoff = Some(notice);
                    changed = true;
                }
                TurnStreamChunk::TitleGenerating => title_generating = true,
                TurnStreamChunk::TitleUpdated(s) => title_updated = Some(s),
            }
        }

        let r_total = self.reasoning_full.chars().count();
        if self.reasoning_shown_chars < r_total {
            let rem = r_total - self.reasoning_shown_chars;
            self.reasoning_shown_chars += rem.div_ceil(3).max(6).min(rem);
            changed = true;
        }
        let c_total = self.content_full.chars().count();
        if self.content_shown_chars < c_total {
            let rem = c_total - self.content_shown_chars;
            self.content_shown_chars += rem.div_ceil(3).max(4).min(rem);
            changed = true;
        }
        (changed, title_updated, title_generating)
    }
}

pub struct TitleRewriteAnim {
    old_chars: Vec<char>,
    new_chars: Vec<char>,
    started_at: Instant,
    erase_ms: f32,
    type_ms: f32,
}

impl TitleRewriteAnim {
    pub fn new(old_title: &str, new_title: &str) -> Self {
        let old_chars: Vec<char> = old_title.chars().collect();
        let new_chars: Vec<char> = new_title.chars().collect();
        Self {
            erase_ms: (old_chars.len() as f32 * 10.0).clamp(160.0, 280.0),
            type_ms: (new_chars.len() as f32 * 12.0).clamp(200.0, 380.0),
            old_chars,
            new_chars,
            started_at: Instant::now(),
        }
    }

    pub fn is_done(&self) -> bool {
        self.started_at.elapsed().as_secs_f32() * 1000.0 >= self.erase_ms + self.type_ms + 80.0
    }

    pub fn sample(&self) -> (String, bool, bool) {
        let elapsed_ms = self.started_at.elapsed().as_secs_f32() * 1000.0;
        if elapsed_ms < self.erase_ms {
            let keep = ((1.0 - ease_in_quad(elapsed_ms / self.erase_ms))
                * self.old_chars.len() as f32)
                .round() as usize;
            (self.old_chars.iter().take(keep).collect(), true, false)
        } else if elapsed_ms < self.erase_ms + self.type_ms {
            let show = (ease_out_cubic((elapsed_ms - self.erase_ms) / self.type_ms)
                * self.new_chars.len() as f32)
                .round() as usize;
            (self.new_chars.iter().take(show).collect(), true, true)
        } else {
            (self.new_chars.iter().collect(), false, true)
        }
    }
}

pub fn format_message_timestamp(ts: DateTime<Utc>) -> String {
    let local = ts.with_timezone(&Local);
    if local.date_naive() == Local::now().date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m/%d %H:%M").to_string()
    }
}

pub fn format_relative_active_time(updated_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - updated_at).num_seconds().max(0);
    if secs < 60 {
        "now".into()
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else if secs < 86_400 * 30 {
        format!("{}d", secs / 86_400)
    } else if secs < 86_400 * 365 {
        format!("{}mo", secs / (86_400 * 30))
    } else {
        format!("{}y", secs / (86_400 * 365))
    }
}

pub fn format_working_duration(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3_600)
    }
}

pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SessionTelemetry {
    pub turns: usize,
    pub steps: usize,
    pub tok_per_sec: Option<u64>,
    pub total_tokens: u64,
    pub cache_hit_pct: u8,
    pub context_pct: u8,
}

pub fn compute_session_telemetry(
    events: &[ThreadEvent],
    active_stream: Option<&ActiveStreamState>,
    context_window: u64,
) -> SessionTelemetry {
    let mut turns = 0usize;
    let mut steps = 0usize;
    let mut prompt_sum = 0u64;
    let mut completion_sum = 0u64;
    let mut cache_hit_sum = 0u64;
    let mut duration_ms_sum = 0u64;
    let mut latest_context = 0u64;
    let mut fallback_chars = 0u64;
    let mut prev_was_tool_step = false;

    for ev in events {
        match ev {
            ThreadEvent::UserMessage { content, .. } => {
                turns += 1;
                fallback_chars += content.chars().count() as u64;
                prev_was_tool_step = false;
            }
            ThreadEvent::AssistantMessage {
                content,
                reasoning_summary,
                usage,
                ..
            } => {
                steps += 1;
                fallback_chars += content.chars().count() as u64
                    + reasoning_summary
                        .as_ref()
                        .map_or(0, |r| r.chars().count() as u64);
                if let Some(u) = usage {
                    prompt_sum += u.prompt_tokens;
                    completion_sum += u.completion_tokens;
                    cache_hit_sum += u.cache_hit_tokens;
                    duration_ms_sum += u.duration_ms;
                    if u.prompt_tokens + u.completion_tokens > 0 {
                        latest_context = u.prompt_tokens + u.completion_tokens;
                    }
                }
                prev_was_tool_step = false;
            }
            ThreadEvent::ToolInvoked {
                call,
                brief,
                reasoning_content,
                usage,
                ..
            } => {
                if usage.is_some() || !prev_was_tool_step {
                    steps += 1;
                }
                prev_was_tool_step = true;
                fallback_chars += call.arguments_json.chars().count() as u64
                    + brief.as_ref().map_or(0, |b| b.chars().count() as u64)
                    + reasoning_content
                        .as_ref()
                        .map_or(0, |r| r.chars().count() as u64);
                if let Some(u) = usage {
                    prompt_sum += u.prompt_tokens;
                    completion_sum += u.completion_tokens;
                    cache_hit_sum += u.cache_hit_tokens;
                    duration_ms_sum += u.duration_ms;
                    if u.prompt_tokens + u.completion_tokens > 0 {
                        latest_context = u.prompt_tokens + u.completion_tokens;
                    }
                }
            }
            ThreadEvent::ToolCompleted { result, .. } => {
                fallback_chars += result.output.chars().count() as u64;
                prev_was_tool_step = false;
            }
            ThreadEvent::Compacted {
                summary,
                estimated_tokens_after,
                ..
            } => {
                fallback_chars = summary.chars().count() as u64;
                if *estimated_tokens_after > 0 {
                    latest_context = *estimated_tokens_after;
                }
                prev_was_tool_step = false;
            }
            ThreadEvent::SubagentUpdated { .. } => {}
            ThreadEvent::ContextHandoff { strategy, .. } => {
                if matches!(strategy, dive_proto::ContextHandoffStrategy::FreshContext) {
                    fallback_chars = 0;
                    latest_context = 0;
                }
                prev_was_tool_step = false;
            }
        }
    }

    let mut live_tps: Option<u64> = None;
    if let Some(stream) = active_stream {
        steps += stream.steps.max(1);
        prompt_sum += stream.live_usage.prompt_tokens;
        completion_sum += stream.live_usage.completion_tokens;
        cache_hit_sum += stream.live_usage.cache_hit_tokens;
        duration_ms_sum += stream.live_usage.duration_ms;
        if stream.live_context_tokens > 0 {
            latest_context = stream.live_context_tokens;
        }
        let elapsed_s = stream.started_at.elapsed().as_secs_f64();
        let est_out = stream
            .live_usage
            .completion_tokens
            .max((stream.streamed_chars as u64) / 3);
        if elapsed_s >= 0.4 && est_out > 0 {
            live_tps = Some((est_out as f64 / elapsed_s).round() as u64);
        }
        fallback_chars += stream.streamed_chars as u64;
    }

    let total_tokens = if prompt_sum + completion_sum > 0 {
        prompt_sum + completion_sum
    } else {
        fallback_chars / 4
    };
    if latest_context == 0 && total_tokens > 0 {
        latest_context = total_tokens;
    }

    let tok_per_sec = live_tps.or_else(|| {
        if completion_sum > 0 && duration_ms_sum >= 100 {
            Some(((completion_sum as f64) / (duration_ms_sum as f64 / 1000.0)).round() as u64)
        } else {
            None
        }
    });
    let cache_hit_pct = cache_hit_sum
        .saturating_mul(100)
        .checked_div(prompt_sum)
        .unwrap_or(0)
        .min(100) as u8;
    let ctx_win = context_window.max(1);
    let context_pct = ((latest_context.saturating_mul(100)) / ctx_win).min(100) as u8;

    SessionTelemetry {
        turns,
        steps,
        tok_per_sec,
        total_tokens,
        cache_hit_pct,
        context_pct,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnoozePreset {
    In1Hour,
    LaterToday,
    TomorrowMorning,
    NextWeek,
}

impl SnoozePreset {
    pub const ALL: [Self; 4] = [
        Self::In1Hour,
        Self::LaterToday,
        Self::TomorrowMorning,
        Self::NextWeek,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::In1Hour => "In 1 hour",
            Self::LaterToday => "Later today",
            Self::TomorrowMorning => "Tomorrow morning",
            Self::NextWeek => "Next week",
        }
    }

    pub fn target_utc(self, now_local: DateTime<Local>) -> DateTime<Utc> {
        use chrono::{Datelike, Duration as ChronoDur, NaiveTime, TimeZone, Weekday};
        let target_local = match self {
            Self::In1Hour => now_local + ChronoDur::hours(1),
            Self::LaterToday => now_local + ChronoDur::hours(3),
            Self::TomorrowMorning => {
                let next_day = now_local.date_naive() + ChronoDur::days(1);
                let dt = next_day.and_time(NaiveTime::from_hms_opt(9, 0, 0).unwrap());
                Local
                    .from_local_datetime(&dt)
                    .earliest()
                    .unwrap_or_else(|| now_local + ChronoDur::hours(18))
            }
            Self::NextWeek => {
                let days_from_mon = match now_local.weekday() {
                    Weekday::Mon => 7,
                    Weekday::Tue => 6,
                    Weekday::Wed => 5,
                    Weekday::Thu => 4,
                    Weekday::Fri => 3,
                    Weekday::Sat => 2,
                    Weekday::Sun => 1,
                };
                let next_mon = now_local.date_naive() + ChronoDur::days(days_from_mon);
                let dt = next_mon.and_time(NaiveTime::from_hms_opt(9, 0, 0).unwrap());
                Local
                    .from_local_datetime(&dt)
                    .earliest()
                    .unwrap_or_else(|| now_local + ChronoDur::days(days_from_mon))
            }
        };
        target_local.with_timezone(&Utc)
    }

    pub fn subtitle(self, now_local: DateTime<Local>) -> String {
        let target = self.target_utc(now_local).with_timezone(&Local);
        format_snooze_until_short(target, now_local)
    }
}

pub fn format_snooze_until_short(target_local: DateTime<Local>, now_local: DateTime<Local>) -> String {
    if target_local.date_naive() == now_local.date_naive() {
        target_local.format("%H:%M").to_string()
    } else if target_local.date_naive() == now_local.date_naive() + chrono::Duration::days(1) {
        format!("Tomorrow {}", target_local.format("%H:%M"))
    } else {
        target_local.format("%a %H:%M").to_string()
    }
}

pub fn format_snooze_remaining(until: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (until - now).num_seconds().max(0);
    if secs < 60 {
        "<1m".into()
    } else if secs < 3_600 {
        format!("{}m", (secs + 59) / 60)
    } else if secs < 86_400 {
        format!("{}h", (secs + 1_799) / 3_600)
    } else {
        format!("{}d", (secs + 43_199) / 86_400)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarBucket {
    Pinned,
    Active,
    Working,
    Snoozed,
    Settled,
    Projects,
}

#[derive(Debug, Clone, Copy)]
struct RowAnim {
    from_y: f32,
    fade_in: bool,
    started_at: Instant,
}

const SIDEBAR_MOTION_MS: f32 = 180.0;

#[derive(Debug, Default)]
pub struct SidebarMotion {
    slots: HashMap<ThreadId, (SidebarBucket, f32)>,
    anims: HashMap<ThreadId, RowAnim>,
}

impl SidebarMotion {
    pub fn sync(&mut self, next: &[(ThreadId, SidebarBucket, f32)], now: Instant) -> bool {
        self.prune(now);
        if self.slots.is_empty() {
            for &(tid, bucket, y) in next {
                self.slots.insert(tid, (bucket, y));
            }
            return false;
        }

        let mut next_slots = HashMap::with_capacity(next.len());
        for &(tid, bucket, new_y) in next {
            next_slots.insert(tid, (bucket, new_y));
            if let Some(&(old_bucket, old_y)) = self.slots.get(&tid) {
                let rem_y = self.sample(tid, now).0;
                if old_bucket == bucket {
                    let delta = (old_y + rem_y) - new_y;
                    if delta.abs() > 1.0 {
                        self.anims.insert(
                            tid,
                            RowAnim {
                                from_y: delta.clamp(-320.0, 320.0),
                                fade_in: false,
                                started_at: now,
                            },
                        );
                    }
                } else {
                    // Cross-section move (Active <-> Working <-> Settled <-> Pinned): smooth fade-slide.
                    let travel = if new_y >= old_y { -20.0 } else { 20.0 };
                    self.anims.insert(
                        tid,
                        RowAnim {
                            from_y: travel,
                            fade_in: true,
                            started_at: now,
                        },
                    );
                }
            } else {
                // Newly visible row (created or shelf expanded).
                self.anims.insert(
                    tid,
                    RowAnim {
                        from_y: -14.0,
                        fade_in: true,
                        started_at: now,
                    },
                );
            }
        }
        self.anims.retain(|tid, _| next_slots.contains_key(tid));
        self.slots = next_slots;
        !self.anims.is_empty()
    }

    pub fn sample(&self, tid: ThreadId, now: Instant) -> (f32, f32) {
        let Some(anim) = self.anims.get(&tid) else {
            return (0.0, 1.0);
        };
        let t = (now.saturating_duration_since(anim.started_at).as_secs_f32() * 1000.0
            / SIDEBAR_MOTION_MS)
            .clamp(0.0, 1.0);
        let eased = ease_out_cubic(t);
        let offset_y = anim.from_y * (1.0 - eased);
        let opacity = if anim.fade_in { eased } else { 1.0 };
        (offset_y, opacity)
    }

    pub fn prune(&mut self, now: Instant) {
        self.anims.retain(|_, a| {
            now.saturating_duration_since(a.started_at).as_secs_f32() * 1000.0 < SIDEBAR_MOTION_MS
        });
    }

    pub fn has_active(&self) -> bool {
        !self.anims.is_empty()
    }
}

pub fn thread_matches_search_query(
    thread: &ThreadSummary,
    projects: &[ProjectEntry],
    query_lower: &str,
) -> bool {
    if query_lower.is_empty()
        || thread.title.to_ascii_lowercase().contains(query_lower)
        || thread
            .id
            .0
            .to_string()
            .to_ascii_lowercase()
            .contains(query_lower)
    {
        return true;
    }
    if thread
        .worktree_branch
        .as_deref()
        .is_some_and(|b| b.to_ascii_lowercase().contains(query_lower))
    {
        return true;
    }
    let matches_path = |p_str: &str| {
        p_str.to_ascii_lowercase().contains(query_lower)
            || projects
                .iter()
                .any(|p| p.path == p_str && p.name.to_ascii_lowercase().contains(query_lower))
    };
    thread.worktree.as_deref().is_some_and(matches_path)
        || thread.project_root.as_deref().is_some_and(matches_path)
}

pub fn provider_is_local_no_key(p: &ProviderProfile) -> bool {
    p.preset_id
        .as_deref()
        .and_then(find_provider_preset)
        .is_some_and(|preset| !preset.requires_api_key)
}

pub fn provider_brand_color(provider: Option<&ProviderProfile>) -> u32 {
    match provider.map(|p| p.preset_id.as_deref().unwrap_or(p.id.as_str())) {
        Some("openai") => 0x34d399,
        Some("anthropic") => 0xf59e0b,
        Some("gemini") => 0x818cf8,
        Some("openrouter") => 0xa78bfa,
        Some("xai") => 0xe5e7eb,
        Some("groq") => 0xfb923c,
        Some("moonshot") => 0x60a5fa,
        Some("zhipu") => 0x3b82f6,
        Some("dashscope") => 0x8b5cf6,
        Some("siliconflow") => 0xec4899,
        Some("agy" | "gemini-acp") => 0x818cf8,
        Some("claude") => 0xf59e0b,
        Some("codex") => 0x10b981,
        Some("opencode") => 0x38bdf8,
        Some("pi") => 0xec4899,
        Some("dive-acp") => 0x22d3ee,
        _ => 0x38bdf8,
    }
}

pub fn default_runtime_settings() -> RuntimeSettingsSnapshot {
    RuntimeSettingsSnapshot {
        providers: vec![ProviderProfile {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.deepseek.com/v1".into(),
            has_api_key: false,
            models: vec!["deepseek-reasoner".into(), "deepseek-chat".into()],
            preset_id: Some("deepseek".into()),
            context_window: None,
            max_output_tokens: None,
            model_context_windows: std::collections::BTreeMap::new(),
            model_protocols: std::collections::BTreeMap::new(),
            acp_command: None,
            acp_args: Vec::new(),
            acp_env: std::collections::BTreeMap::new(),
        }],
        active_provider_id: "deepseek".into(),
        active_model: "deepseek-reasoner".into(),
        reasoning_effort: ReasoningEffort::Medium,
        sandbox_mode: SandboxMode::WorktreeOnly,
        projects: vec![],
        active_project_id: None,
    }
}

pub fn shorten_home_path(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && path.starts_with(&home)
    {
        return format!("~{}", &path[home.len()..]);
    }
    path.to_string()
}

pub fn attachment_cache_key(att: &ImageAttachment) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    att.media_type.hash(&mut h);
    att.data_base64.len().hash(&mut h);
    att.data_base64[..att.data_base64.len().min(256)].hash(&mut h);
    att.data_base64[att.data_base64.len().saturating_sub(256)..].hash(&mut h);
    h.finish()
}

pub fn detect_image_format(
    path: Option<&Path>,
    bytes: &[u8],
) -> Option<(ImageFormat, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((ImageFormat::Png, "image/png"));
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some((ImageFormat::Jpeg, "image/jpeg"));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some((ImageFormat::Gif, "image/gif"));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some((ImageFormat::Webp, "image/webp"));
    }
    if bytes.starts_with(b"BM") {
        return Some((ImageFormat::Bmp, "image/bmp"));
    }
    match path?.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some((ImageFormat::Png, "image/png")),
        "jpg" | "jpeg" => Some((ImageFormat::Jpeg, "image/jpeg")),
        "webp" => Some((ImageFormat::Webp, "image/webp")),
        "gif" => Some((ImageFormat::Gif, "image/gif")),
        "bmp" => Some((ImageFormat::Bmp, "image/bmp")),
        "tif" | "tiff" => Some((ImageFormat::Tiff, "image/tiff")),
        _ => None,
    }
}

pub fn load_image_from_path(path: &Path, id: u64) -> Result<PendingImage, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("Failed to read `{}`: {e}", path.display()))?;
    if bytes.is_empty() {
        return Err(format!("Image `{}` is empty.", path.display()));
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "Image `{}` exceeds the 20 MB limit ({:.1} MB).",
            path.display(),
            bytes.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let (format, media_type) = detect_image_format(Some(path), &bytes).ok_or_else(|| {
        format!(
            "Unsupported image format: `{}` (PNG, JPEG, WebP, GIF supported).",
            path.display()
        )
    })?;
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty());
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(PendingImage {
        id,
        attachment: ImageAttachment {
            media_type: media_type.to_string(),
            data_base64,
            filename,
        },
        preview: Arc::new(Image { format, bytes, id }),
    })
}

pub fn detect_file_mime(path: &Path, bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if let Some(ext) = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
    {
        match ext.as_str() {
            "pdf" => return "application/pdf",
            "md" | "markdown" => return "text/markdown",
            "json" | "jsonl" => return "application/json",
            "yaml" | "yml" => return "application/x-yaml",
            "toml" => return "application/toml",
            "csv" => return "text/csv",
            "tsv" => return "text/tab-separated-values",
            "xml" => return "application/xml",
            "html" | "htm" => return "text/html",
            "css" => return "text/css",
            "js" | "mjs" | "cjs" => return "text/javascript",
            "ts" | "tsx" => return "text/typescript",
            "rs" | "py" | "go" | "c" | "h" | "cc" | "cpp" | "hpp" | "java" | "kt" | "swift"
            | "rb" | "sh" | "bash" | "zsh" | "sql" | "txt" | "log" | "ini" | "cfg" | "conf"
            | "env" | "diff" | "patch" => return "text/plain",
            "docx" => {
                return "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
            }
            "xlsx" => return "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "pptx" => {
                return "application/vnd.openxmlformats-officedocument.presentationml.presentation";
            }
            "zip" => return "application/zip",
            _ => {}
        }
    }
    if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

pub fn load_file_from_path(path: &Path, id: u64) -> Result<PendingFile, String> {
    if path.is_dir() {
        return Err(format!("Cannot attach directory `{}`.", path.display()));
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("Failed to read `{}`: {e}", path.display()))?;
    if bytes.is_empty() {
        return Err(format!("File `{}` is empty.", path.display()));
    }
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "File `{}` exceeds the 20 MB limit ({:.1} MB).",
            path.display(),
            bytes.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "attachment".into());
    let media_type = detect_file_mime(path, &bytes).to_string();
    let size_bytes = bytes.len() as u64;
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(PendingFile {
        id,
        attachment: FileAttachment {
            filename,
            media_type,
            data_base64,
            size_bytes,
            file_id: None,
        },
    })
}

pub fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub fn pending_from_gpui_image(
    image: Image,
    id: u64,
    index: usize,
) -> Result<PendingImage, String> {
    if image.bytes.is_empty() {
        return Err("Clipboard image is empty.".into());
    }
    if image.bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "Clipboard image exceeds the 20 MB limit ({:.1} MB).",
            image.bytes.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let (format, media_type) =
        detect_image_format(None, &image.bytes).unwrap_or((image.format, image.format.mime_type()));
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&image.bytes);
    Ok(PendingImage {
        id,
        attachment: ImageAttachment {
            media_type: media_type.to_string(),
            data_base64,
            filename: Some(format!("pasted-{}.{}", index + 1, format.extension())),
        },
        preview: Arc::new(Image {
            format,
            bytes: image.bytes,
            id,
        }),
    })
}

pub fn decode_attachment_preview(att: &ImageAttachment) -> Option<Arc<Image>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(att.data_base64.trim())
        .ok()?;
    let format = ImageFormat::from_mime_type(&att.media_type)
        .or_else(|| detect_image_format(None, &bytes).map(|(f, _)| f))?;
    Some(Arc::new(Image {
        format,
        bytes,
        id: attachment_cache_key(att),
    }))
}

pub fn ease_out_cubic(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

pub fn ease_in_quad(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t
}

pub fn anim_progress(started: Option<Instant>, duration_ms: f32) -> f32 {
    started.map_or(1.0, |t0| {
        ease_out_cubic((t0.elapsed().as_secs_f32() * 1000.0) / duration_ms)
    })
}

pub fn parse_hex_color(s: &str) -> Option<u32> {
    let t = s.trim().trim_start_matches('#');
    (t.len() == 6)
        .then(|| u32::from_str_radix(t, 16).ok())
        .flatten()
}

pub fn peer_accent_from_id(id: &WhaleId) -> u32 {
    const PALETTE: [u32; 6] = [0x34d399, 0x38bdf8, 0xa78bfa, 0xfbbf24, 0xf472b6, 0x2dd4bf];
    let h =
        id.0.bytes()
            .fold(0usize, |a, b| a.wrapping_mul(31).wrapping_add(b as usize));
    PALETTE[h % PALETTE.len()]
}

pub fn project_monogram(label: Option<&str>) -> String {
    let Some(raw) = label.map(str::trim).filter(|s| !s.is_empty()) else {
        return "NP".into();
    };
    let parts: Vec<&str> = raw
        .split(|c: char| c == '_' || c == '-' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() >= 2 {
        let a = parts[0].chars().next().unwrap_or('?');
        let b = parts[1].chars().next().unwrap_or('?');
        return format!("{a}{b}").to_ascii_uppercase();
    }
    let chars: Vec<char> = raw.chars().collect();
    match chars.as_slice() {
        [] => "NP".into(),
        [a] => a.to_ascii_uppercase().to_string(),
        [a, .., b] => format!("{a}{b}").to_ascii_uppercase(),
    }
}

pub fn project_badge_palette(label: Option<&str>) -> (u32, u32) {
    let Some(name) = label.map(str::trim).filter(|s| !s.is_empty()) else {
        return (0x20232d, 0x8b92a5);
    };
    const PALETTE: [(u32, u32); 6] = [
        (0x3a3216, 0xfacc15), // warm gold
        (0x2d1f42, 0xc084fc), // violet
        (0x1a2a42, 0x60a5fa), // sky blue
        (0x15342b, 0x34d399), // emerald
        (0x3b1d2b, 0xf472b6), // rose
        (0x173238, 0x22d3ee), // cyan
    ];
    let h = name
        .bytes()
        .fold(0usize, |a, b| a.wrapping_mul(31).wrapping_add(b as usize));
    PALETTE[h % PALETTE.len()]
}

pub fn take_chars(s: &str, count: usize) -> String {
    s.chars().take(count).collect()
}

pub fn clip_one_line(s: &str, max_chars: usize) -> String {
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = compact.chars().take(max_chars).collect();
    if compact.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Extract a clean first-line headline for a collapsible thinking entry (T3-style).
pub fn extract_thinking_headline(text: &str, max_chars: usize) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .map(|l| l.trim_start_matches(['#', '*', '-', '>', ' ']).trim())
        .find(|l| !l.is_empty())?;
    let cleaned = clip_one_line(line, max_chars);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Format a tool call's primary input cleanly for the expanded command/tool viewport
/// (e.g. raw shell command for `run_command` instead of escaped JSON).
pub fn format_tool_input_preview(call: &ToolCall) -> Option<String> {
    let v: serde_json::Value =
        serde_json::from_str(&call.arguments_json).unwrap_or(serde_json::Value::Null);
    match call.name.as_str() {
        "run_command" => {
            if let Some(c) = v["command"].as_str().filter(|s| !s.trim().is_empty()) {
                return Some(c.trim().to_string());
            }
            let prog = v["program"].as_str().unwrap_or("").trim();
            if prog.is_empty() {
                return None;
            }
            let args: Vec<&str> = v["args"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            if matches!(prog, "sh" | "/bin/sh" | "zsh" | "/bin/zsh" | "bash")
                && args.len() == 2
                && args[0] == "-c"
            {
                Some(args[1].trim().to_string())
            } else if args.is_empty() {
                Some(prog.to_string())
            } else {
                Some(format!("{prog} {}", args.join(" ")))
            }
        }
        "read_file" => {
            let path = v["path"].as_str()?.trim();
            let range = match (v["start_line"].as_u64(), v["end_line"].as_u64()) {
                (Some(s), Some(e)) => format!("{path} (lines {s}–{e})"),
                (Some(s), None) => format!("{path} (from line {s})"),
                _ => path.to_string(),
            };
            Some(range)
        }
        "edit_file" => {
            let path = v["path"].as_str().unwrap_or("");
            let old_s = v["old_string"].as_str().unwrap_or("");
            let new_s = v["new_string"].as_str().unwrap_or("");
            Some(format!(
                "{path}\n--- old ---\n{}\n+++ new +++\n{}",
                take_chars(old_s, 1200),
                take_chars(new_s, 1200)
            ))
        }
        "multi_edit" => {
            let edits = v["edits"].as_array()?;
            let mut lines = Vec::new();
            for item in edits.iter().take(6) {
                let path = item["path"].as_str().unwrap_or("");
                let old_s = take_chars(item["old_string"].as_str().unwrap_or(""), 200);
                let new_s = take_chars(item["new_string"].as_str().unwrap_or(""), 200);
                lines.push(format!("{path}\n- {old_s}\n+ {new_s}"));
            }
            if edits.len() > 6 {
                lines.push(format!("... (+{} more edits)", edits.len() - 6));
            }
            Some(lines.join("\n\n"))
        }
        "subagent" => {
            let mode = v["mode"].as_str().unwrap_or("read_only");
            let task = v["task"].as_str().unwrap_or("");
            let bg = if v["run_in_background"].as_bool().unwrap_or(false) {
                " · background"
            } else {
                ""
            };
            Some(format!("[{mode}{bg}]\n{}", take_chars(task, 1600)))
        }
        "subagent_output" => {
            let id = v["subagent_id"].as_str().unwrap_or("list all");
            Some(format!("subagent_id: {id}"))
        }
        "write_file" => {
            let path = v["path"].as_str().unwrap_or("");
            let content = v["content"].as_str().unwrap_or("");
            let extra = if content.chars().count() > 2400 {
                format!("\n... ({} bytes total)", content.len())
            } else {
                String::new()
            };
            Some(format!("{path}\n{}{extra}", take_chars(content, 2400)))
        }
        "search_text" => {
            let q = v["query"].as_str().unwrap_or("");
            let path = v["path"].as_str().unwrap_or(".");
            Some(format!("rg {q:?} {path}"))
        }
        "web_search" => v["query"].as_str().map(|q| format!("search: {q}")),
        "web_fetch" => v["url"].as_str().map(|u| format!("GET {u}")),
        _ => {
            let trimmed = call.arguments_json.trim();
            (!trimmed.is_empty() && trimmed != "{}").then(|| trimmed.to_string())
        }
    }
}

/// Format a tool call into a short `(verb, target)` pair for expanded tool rows.
pub fn describe_tool_call(call: &ToolCall) -> (String, String) {
    let v: serde_json::Value =
        serde_json::from_str(&call.arguments_json).unwrap_or(serde_json::Value::Null);
    match call.name.as_str() {
        "read_file" => {
            let path = v["path"].as_str().unwrap_or("");
            let range = match (v["start_line"].as_u64(), v["end_line"].as_u64()) {
                (Some(s), Some(e)) => format!("{path}:{s}-{e}"),
                (Some(s), None) => format!("{path}:{s}+"),
                _ => path.to_string(),
            };
            ("Read".into(), clip_one_line(&range, 72))
        }
        "write_file" => (
            "Wrote".into(),
            clip_one_line(v["path"].as_str().unwrap_or(""), 72),
        ),
        "edit_file" => (
            "Edited".into(),
            clip_one_line(v["path"].as_str().unwrap_or(""), 72),
        ),
        "multi_edit" => {
            let count = v["edits"].as_array().map(Vec::len).unwrap_or(0);
            let first = v["edits"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|e| e["path"].as_str())
                .unwrap_or("");
            let label = if count <= 1 {
                first.to_string()
            } else {
                format!("{count} edits ({first}, ...)")
            };
            ("Multi-edited".into(), clip_one_line(&label, 72))
        }
        "subagent" => {
            let mode = v["mode"].as_str().unwrap_or("read_only");
            let task = v["task"].as_str().unwrap_or("");
            let prefix = if v["run_in_background"].as_bool().unwrap_or(false) {
                format!("Background subagent ({mode})")
            } else {
                format!("Subagent ({mode})")
            };
            (prefix, clip_one_line(task, 72))
        }
        "subagent_output" => {
            let id = v["subagent_id"].as_str().unwrap_or("all");
            ("Subagent output".into(), id.to_string())
        }
        "web_search" => (
            "Searched web".into(),
            clip_one_line(v["query"].as_str().unwrap_or(""), 72),
        ),
        "web_fetch" => (
            "Fetched".into(),
            clip_one_line(v["url"].as_str().unwrap_or(""), 72),
        ),
        "list_dir" => (
            "Listed".into(),
            clip_one_line(v["path"].as_str().unwrap_or("."), 72),
        ),
        "find_files" => {
            let path = v["path"].as_str().unwrap_or(".");
            let target = match (v["query"].as_str(), v["extension"].as_str()) {
                (Some(q), _) if !q.is_empty() => format!("{q} in {path}"),
                (_, Some(ext)) if !ext.is_empty() => {
                    format!("*.{} in {path}", ext.trim_start_matches('.'))
                }
                _ => path.to_string(),
            };
            ("Found files".into(), clip_one_line(&target, 72))
        }
        "search_text" => {
            let q = v["query"].as_str().unwrap_or("");
            let path = v["path"].as_str().unwrap_or(".");
            (
                "Searched".into(),
                clip_one_line(&format!("\"{q}\" in {path}"), 72),
            )
        }
        "run_command" => {
            let cmd = if let Some(c) = v["command"].as_str().filter(|s| !s.trim().is_empty()) {
                c.to_string()
            } else {
                let prog = v["program"].as_str().unwrap_or("");
                let args: Vec<&str> = v["args"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                    .unwrap_or_default();
                // Unwrap legacy `sh -c "<cmd>"` so persisted history stays readable.
                if matches!(prog, "sh" | "/bin/sh" | "zsh" | "/bin/zsh" | "bash")
                    && args.len() == 2
                    && args[0] == "-c"
                {
                    args[1].to_string()
                } else if args.is_empty() {
                    prog.to_string()
                } else {
                    format!("{prog} {}", args.join(" "))
                }
            };
            let verb = if v["run_in_background"].as_bool().unwrap_or(false) {
                "Started"
            } else {
                "Ran"
            };
            (verb.into(), clip_one_line(&cmd, 72))
        }
        "job_output" => (
            "Checked job".into(),
            clip_one_line(v["job_id"].as_str().unwrap_or(""), 72),
        ),
        "job_list" => ("Listed jobs".into(), String::new()),
        "job_kill" => (
            "Stopped job".into(),
            clip_one_line(v["job_id"].as_str().unwrap_or(""), 72),
        ),
        "todo_write" => {
            if let Some(items) = v["items"].as_array() {
                let count = items.len();
                let done = items
                    .iter()
                    .filter(|i| i["status"].as_str() == Some("completed"))
                    .count();
                ("Updated checklist".into(), format!("{done}/{count} done"))
            } else if let Some(updates) = v["updates"].as_array() {
                let done = updates
                    .iter()
                    .filter(|i| i["status"].as_str() == Some("completed"))
                    .count();
                let summary = if done > 0 {
                    format!("{done} completed ({} updated)", updates.len())
                } else {
                    format!("{} updated", updates.len())
                };
                ("Updated checklist".into(), summary)
            } else {
                ("Updated checklist".into(), String::new())
            }
        }
        other => (other.to_string(), clip_one_line(&call.arguments_json, 72)),
    }
}

/// Produce a T3-style collapsed summary string (e.g. `"Ran 5 commands and read 2 files"`) and error count.
pub fn summarize_tool_calls<'a, I>(items: I) -> (String, usize)
where
    I: IntoIterator<Item = (&'a ToolCall, Option<&'a ToolResult>)>,
{
    let (mut commands, mut reads, mut writes, mut searches, mut explores, mut others, mut failed) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for (call, res) in items {
        if res.is_some_and(|r| r.is_error) {
            failed += 1;
        }
        match call.name.as_str() {
            "run_command" | "job_output" | "job_list" | "job_kill" => commands += 1,
            "read_file" | "web_fetch" => reads += 1,
            "write_file" | "edit_file" | "multi_edit" => writes += 1,
            "search_text" | "web_search" => searches += 1,
            "list_dir" | "find_files" => explores += 1,
            _ => others += 1,
        }
    }
    let plural = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("{n} {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let mut parts: Vec<String> = Vec::new();
    if commands > 0 {
        parts.push(format!("ran {}", plural(commands, "command", "commands")));
    }
    if reads > 0 {
        parts.push(format!("read {}", plural(reads, "file", "files")));
    }
    if writes > 0 {
        parts.push(format!("edited {}", plural(writes, "file", "files")));
    }
    if searches > 0 {
        parts.push(format!("searched {}", plural(searches, "time", "times")));
    }
    if explores > 0 {
        parts.push(format!("explored {}", plural(explores, "path", "paths")));
    }
    if others > 0 {
        parts.push(format!("ran {}", plural(others, "tool", "tools")));
    }
    let joined = match parts.len() {
        0 => "Worked".to_string(),
        1 => parts.remove(0),
        2 => format!("{} and {}", parts[0], parts[1]),
        _ => {
            let last = parts.pop().unwrap();
            format!("{}, and {last}", parts.join(", "))
        }
    };
    let mut chars = joined.chars();
    let capitalized = match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => "Worked".to_string(),
    };
    (capitalized, failed)
}

pub fn format_elapsed_compact(secs: f32) -> String {
    let total = secs.max(0.0) as u64;
    if total >= 60 {
        format!("{}m {}s", total / 60, total % 60)
    } else if total >= 10 {
        format!("{total}s")
    } else {
        format!("{secs:.1}s")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTaskItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

pub fn parse_todo_write_args(args_json: &str) -> Vec<SessionTaskItem> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(args_json) else {
        return Vec::new();
    };
    let Some(arr) = v.get("items").and_then(|a| a.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let content = item
                .get("content")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            let status = item
                .get("status")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| matches!(*s, "pending" | "in_progress" | "completed"))
                .unwrap_or("pending")
                .to_string();
            let id = item
                .get("id")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("{}", idx + 1));
            Some(SessionTaskItem {
                id,
                content,
                status,
            })
        })
        .collect()
}

pub fn apply_todo_write_args(items: &mut Vec<SessionTaskItem>, args_json: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(args_json) else {
        return false;
    };
    if v.get("items").and_then(|a| a.as_array()).is_some() {
        *items = parse_todo_write_args(args_json);
        return true;
    }
    let Some(updates) = v.get("updates").and_then(|a| a.as_array()) else {
        return false;
    };
    let mut changed = false;
    for upd in updates {
        let status = upd
            .get("status")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| matches!(*s, "pending" | "in_progress" | "completed"));
        let new_content = upd
            .get("content")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let target_id = upd
            .get("id")
            .and_then(|id| {
                id.as_str()
                    .map(str::trim)
                    .map(ToOwned::to_owned)
                    .or_else(|| id.as_u64().map(|n| n.to_string()))
            })
            .filter(|s| !s.is_empty());
        let pos = if let Some(ref tid) = target_id {
            items.iter().position(|it| it.id == *tid).or_else(|| {
                tid.parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .filter(|&i| i < items.len())
            })
        } else if let Some(c) = new_content {
            items.iter().position(|it| it.content == c)
        } else {
            None
        };
        if let Some(pos) = pos {
            if let Some(st) = status {
                items[pos].status = st.to_string();
                changed = true;
            }
            if let Some(c) = new_content
                && target_id.is_some()
            {
                items[pos].content = c.to_string();
                changed = true;
            }
        }
    }
    changed
}

/// Projects the latest structured checklist (`todo_write`, replaying full `items` and incremental
/// `updates`) from persisted thread events overlaid with any live in-flight streaming tool calls.
pub fn extract_session_tasks(
    events: &[ThreadEvent],
    live_tools: Option<&[LiveToolEntry]>,
) -> Vec<SessionTaskItem> {
    let mut errored_ids: HashSet<&str> = HashSet::new();
    for ev in events {
        if let ThreadEvent::ToolCompleted { result, .. } = ev
            && result.is_error
        {
            errored_ids.insert(result.tool_call_id.as_str());
        }
    }
    let mut latest: Vec<SessionTaskItem> = Vec::new();
    for ev in events {
        if let ThreadEvent::ToolInvoked { call, .. } = ev
            && call.name == "todo_write"
            && !errored_ids.contains(call.id.as_str())
        {
            apply_todo_write_args(&mut latest, &call.arguments_json);
        }
    }
    if let Some(tools) = live_tools {
        for entry in tools {
            if entry.call.name == "todo_write" && !entry.result.as_ref().is_some_and(|r| r.is_error)
            {
                apply_todo_write_args(&mut latest, &entry.call.arguments_json);
            }
        }
    }
    latest
}

/// Projects ordered subagent activity records for the current session by merging persisted
/// `ThreadEvent::SubagentUpdated` snapshots with live streaming updates (live wins per ID).
pub fn extract_session_subagents(
    events: &[ThreadEvent],
    live_subagents: Option<&[SubagentActivity]>,
) -> Vec<SubagentActivity> {
    let mut out: Vec<SubagentActivity> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for ev in events {
        if let ThreadEvent::SubagentUpdated { activity, .. } = ev {
            if let Some(&idx) = index_by_id.get(&activity.subagent_id) {
                out[idx] = activity.clone();
            } else {
                index_by_id.insert(activity.subagent_id.clone(), out.len());
                out.push(activity.clone());
            }
        }
    }
    if let Some(live) = live_subagents {
        for activity in live {
            if let Some(&idx) = index_by_id.get(&activity.subagent_id) {
                out[idx] = activity.clone();
            } else {
                index_by_id.insert(activity.subagent_id.clone(), out.len());
                out.push(activity.clone());
            }
        }
    }
    out
}

pub fn format_subagent_elapsed_ms(elapsed_ms: u64) -> String {
    format_elapsed_compact(elapsed_ms as f32 / 1000.0)
}

pub fn subagent_status_label(status: SubagentRunStatus) -> &'static str {
    match status {
        SubagentRunStatus::Running => "Running",
        SubagentRunStatus::Completed => "Completed",
        SubagentRunStatus::Failed => "Failed",
        SubagentRunStatus::Cancelled => "Cancelled",
    }
}

use base64::Engine as _;
use chrono::{DateTime, Local, Utc};
use crate::composer_triggers::{
    ActiveTrigger, CompletionCandidate, SkillEntry, SlashCommand, TriggerKind, apply_completion,
    build_candidates, collect_project_files, discover_skills, expand_skills_in_prompt,
    parse_active_trigger,
};
use crate::icons::{Icon, icon, icon_rotated};
use crate::ipc_client::{IpcClient, StreamCallOutcome};
use crate::keybindings::{
    KeybindingAction, KeybindingStore, format_keystroke_display, keystroke_from_key_down,
};
use crate::text_input::{
    InputChangedEvent, InputNavEvent, InputNavKey, InputPasteImageEvent, InputSubmitEvent,
    TextInput,
};
use dive_proto::{
    ApprovalDecision, ApprovalRequest, Capability, CapabilityGrant, ImageAttachment,
    IslandEndpoint, LocalIpcRequest, LocalIpcResponse, PresenceEvent, ProjectEntry,
    ProviderCategory, ProviderPreset, ProviderProfile, ProviderProtocol, ReasoningEffort,
    RolePreset, RuntimeSettingsSnapshot, SandboxMode, ThreadEvent, ThreadId, ThreadSummary,
    ToolCall, ToolResult, TurnId, TurnStreamChunk, WhaleActivity, WhaleId, WhaleProfile,
    builtin_provider_presets, find_provider_preset,
};
use gpui::{
    App, ClipboardItem, Context, Entity, ExternalPaths, FocusHandle, Focusable, FontWeight, Image,
    ImageFormat, KeyBinding, KeyDownEvent, MouseButton, ObjectFit, PathPromptOptions,
    ScrollHandle, SharedString, Window, actions, div, img, prelude::*, px, rgb, rgba,
};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

actions!(
    dive_workspace,
    [
        NewThread,
        FocusSessionSearch,
        ToggleSettings,
        ToggleSidebar,
        ToggleTerminal,
        ToggleSidePanel,
        FocusComposer,
        ToggleMessageStyle,
        EscapeAction,
        PrevThread,
        NextThread,
        SelectSlot1,
        SelectSlot2,
        SelectSlot3,
        SelectSlot4,
        RefreshDaemon,
        CloseWindow,
    ]
);

pub fn bind_workspace_keys(cx: &mut App, kb: &KeybindingStore) {
    let cmd_k_taken = KeybindingAction::ALL
        .into_iter()
        .any(|a| kb.binding(a).eq_ignore_ascii_case("cmd-k"));
    let mut bindings = vec![
        KeyBinding::new("escape", EscapeAction, None),
        KeyBinding::new("ctrl-shift-tab", PrevThread, None),
        KeyBinding::new("ctrl-tab", NextThread, None),
        KeyBinding::new("cmd-1", SelectSlot1, None),
        KeyBinding::new("cmd-2", SelectSlot2, None),
        KeyBinding::new("cmd-3", SelectSlot3, None),
        KeyBinding::new("cmd-4", SelectSlot4, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
    ];
    if !cmd_k_taken {
        bindings.push(KeyBinding::new("cmd-k", FocusComposer, None));
    }

    let dynamic: [(KeybindingAction, Box<dyn gpui::Action>); 11] = [
        (KeybindingAction::NewThread, Box::new(NewThread)),
        (
            KeybindingAction::SearchSessions,
            Box::new(FocusSessionSearch),
        ),
        (KeybindingAction::ToggleSettings, Box::new(ToggleSettings)),
        (KeybindingAction::ToggleSidebar, Box::new(ToggleSidebar)),
        (KeybindingAction::ToggleTerminal, Box::new(ToggleTerminal)),
        (KeybindingAction::ToggleSidePanel, Box::new(ToggleSidePanel)),
        (KeybindingAction::FocusComposer, Box::new(FocusComposer)),
        (
            KeybindingAction::ToggleMessageStyle,
            Box::new(ToggleMessageStyle),
        ),
        (KeybindingAction::PrevThread, Box::new(PrevThread)),
        (KeybindingAction::NextThread, Box::new(NextThread)),
        (KeybindingAction::RefreshDaemon, Box::new(RefreshDaemon)),
    ];

    for (action_id, action_box) in dynamic {
        let spec = kb.binding(action_id);
        let loaded = KeyBinding::load(spec, action_box.boxed_clone(), None, false, None, cx)
            .or_else(|_| {
                KeyBinding::load(
                    action_id.default_binding(),
                    action_box,
                    None,
                    false,
                    None,
                    cx,
                )
            });
        if let Ok(binding) = loaded {
            bindings.push(binding);
        }
    }

    cx.bind_keys(bindings);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Keybindings,
    Models,
    Ocean,
}

impl SettingsTab {
    fn title(self) -> &'static str {
        match self {
            SettingsTab::General => "General",
            SettingsTab::Keybindings => "Keybindings",
            SettingsTab::Models => "Models",
            SettingsTab::Ocean => "Ocean & Dive",
        }
    }
}

/// Message presentation density/style, switchable live in Settings -> General.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageStyle {
    /// Classic chat layout: distinct user bubbles and expanded tool/reasoning cards.
    Standard,
    /// Subtle engineering timeline: quiet user prompt blocks and compact collapsible
    /// inline rows for reasoning and tool steps so answers stay front-and-center.
    Subtle,
}

/// Sidebar session organization mode, configured in Settings -> General -> Sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarViewMode {
    /// Group sessions under collapsible project folders (plus No Project).
    Projects,
    /// Unified chronological list across all projects and No Project.
    Sessions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuAnchor {
    Sidebar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidePanelTab {
    Changes,
    Activity,
}

#[derive(Debug, Clone)]
struct GitChangedFile {
    status: String,
    path: String,
    added: usize,
    removed: usize,
}

#[derive(Debug, Clone)]
struct TerminalEntry {
    command: String,
    cwd_display: String,
    output: String,
    exit_code: Option<i32>,
    running: bool,
}

enum TerminalEvent {
    Output(String),
    Cwd(PathBuf),
    Finished(Option<i32>),
}

fn format_message_timestamp(ts: DateTime<Utc>) -> String {
    let local = ts.with_timezone(&Local);
    let now = Local::now();
    if local.date_naive() == now.date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m/%d %H:%M").to_string()
    }
}

fn format_relative_active_time(updated_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - updated_at).num_seconds();
    if secs < 60 {
        "now".into()
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else if secs < 86_400 * 7 {
        format!("{}d", secs / 86_400)
    } else if secs < 86_400 * 30 {
        format!("{}w", secs / (86_400 * 7))
    } else if secs < 86_400 * 365 {
        format!("{}mo", secs / (86_400 * 30))
    } else {
        format!("{}y", secs / (86_400 * 365))
    }
}

fn thread_matches_search_query(
    thread: &ThreadSummary,
    projects: &[ProjectEntry],
    query_lower: &str,
) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    if thread.title.to_ascii_lowercase().contains(query_lower) {
        return true;
    }
    if thread
        .id
        .0
        .to_string()
        .to_ascii_lowercase()
        .contains(query_lower)
    {
        return true;
    }
    if let Some(wt) = thread.worktree.as_deref() {
        if wt.to_ascii_lowercase().contains(query_lower) {
            return true;
        }
        if projects
            .iter()
            .any(|p| p.path == wt && p.name.to_ascii_lowercase().contains(query_lower))
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComposerPopover {
    ProviderModel,
    Effort,
    Sandbox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderPresetFilter {
    All,
    Cloud,
    Gateway,
    Local,
}

impl ProviderPresetFilter {
    fn label(self) -> &'static str {
        match self {
            ProviderPresetFilter::All => "All",
            ProviderPresetFilter::Cloud => "Cloud",
            ProviderPresetFilter::Gateway => "Gateways",
            ProviderPresetFilter::Local => "Local",
        }
    }

    fn matches(self, category: ProviderCategory) -> bool {
        match self {
            ProviderPresetFilter::All => true,
            ProviderPresetFilter::Cloud => category == ProviderCategory::Cloud,
            ProviderPresetFilter::Gateway => category == ProviderCategory::Gateway,
            ProviderPresetFilter::Local => category == ProviderCategory::Local,
        }
    }

    const ALL: [ProviderPresetFilter; 4] = [
        ProviderPresetFilter::All,
        ProviderPresetFilter::Cloud,
        ProviderPresetFilter::Gateway,
        ProviderPresetFilter::Local,
    ];
}

fn provider_is_local_no_key(p: &ProviderProfile) -> bool {
    p.preset_id
        .as_deref()
        .and_then(find_provider_preset)
        .map(|preset| !preset.requires_api_key)
        .unwrap_or(false)
}

fn provider_brand_color(provider: Option<&ProviderProfile>) -> u32 {
    let Some(p) = provider else {
        return 0x38bdf8;
    };
    let key = p.preset_id.as_deref().unwrap_or(p.id.as_str());
    match key {
        "deepseek" => 0x38bdf8,
        "openai" => 0x34d399,
        "anthropic" => 0xf59e0b,
        "gemini" => 0x818cf8,
        "openrouter" => 0xa78bfa,
        "xai" => 0xe5e7eb,
        "groq" => 0xfb923c,
        "moonshot" => 0x60a5fa,
        "zhipu" => 0x3b82f6,
        "dashscope" => 0x8b5cf6,
        "siliconflow" => 0xec4899,
        _ => 0x38bdf8,
    }
}

fn default_runtime_settings() -> RuntimeSettingsSnapshot {
    RuntimeSettingsSnapshot {
        providers: vec![ProviderProfile {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "https://api.deepseek.com/v1".into(),
            has_api_key: false,
            models: vec!["deepseek-reasoner".into(), "deepseek-chat".into()],
            preset_id: Some("deepseek".into()),
        }],
        active_provider_id: "deepseek".into(),
        active_model: "deepseek-reasoner".into(),
        reasoning_effort: ReasoningEffort::Medium,
        sandbox_mode: SandboxMode::WorktreeOnly,
        projects: vec![],
        active_project_id: None,
    }
}

fn shorten_home_path(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && path.starts_with(&home) {
            return format!("~{}", &path[home.len()..]);
        }
    }
    path.to_string()
}

const SIDEBAR_FULL_WIDTH: f32 = 252.0;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_PENDING_IMAGES: usize = 8;

struct PendingImage {
    id: u64,
    attachment: ImageAttachment,
    preview: Arc<Image>,
}

fn attachment_cache_key(att: &ImageAttachment) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    att.media_type.hash(&mut hasher);
    att.data_base64.len().hash(&mut hasher);
    let prefix_len = att.data_base64.len().min(256);
    att.data_base64[..prefix_len].hash(&mut hasher);
    let suffix_start = att.data_base64.len().saturating_sub(256);
    att.data_base64[suffix_start..].hash(&mut hasher);
    hasher.finish()
}

fn detect_image_format(path: Option<&Path>, bytes: &[u8]) -> Option<(ImageFormat, &'static str)> {
    // Magic-byte sniffing first for accuracy even when extensions are missing or mismatched.
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some((ImageFormat::Png, "image/png"));
    }
    if bytes.len() >= 3 && &bytes[..3] == b"\xff\xd8\xff" {
        return Some((ImageFormat::Jpeg, "image/jpeg"));
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some((ImageFormat::Gif, "image/gif"));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some((ImageFormat::Webp, "image/webp"));
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some((ImageFormat::Bmp, "image/bmp"));
    }

    let ext = path
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some((ImageFormat::Png, "image/png")),
        "jpg" | "jpeg" => Some((ImageFormat::Jpeg, "image/jpeg")),
        "webp" => Some((ImageFormat::Webp, "image/webp")),
        "gif" => Some((ImageFormat::Gif, "image/gif")),
        "bmp" => Some((ImageFormat::Bmp, "image/bmp")),
        "tif" | "tiff" => Some((ImageFormat::Tiff, "image/tiff")),
        _ => None,
    }
}

fn load_image_from_path(path: &Path, id: u64) -> Result<PendingImage, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("Failed to read `{}`: {e}", path.display()))?;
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
    let Some((format, media_type)) = detect_image_format(Some(path), &bytes) else {
        return Err(format!(
            "Unsupported image format: `{}` (PNG, JPEG, WebP, GIF supported).",
            path.display()
        ));
    };
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty());
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let attachment = ImageAttachment {
        media_type: media_type.to_string(),
        data_base64,
        filename,
    };
    let preview = Arc::new(Image {
        format,
        bytes,
        id,
    });
    Ok(PendingImage {
        id,
        attachment,
        preview,
    })
}

fn pending_from_gpui_image(image: Image, id: u64, index: usize) -> Result<PendingImage, String> {
    if image.bytes.is_empty() {
        return Err("Clipboard image is empty.".into());
    }
    if image.bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "Clipboard image exceeds the 20 MB limit ({:.1} MB).",
            image.bytes.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let (format, media_type) = detect_image_format(None, &image.bytes)
        .unwrap_or((image.format, image.format.mime_type()));
    let ext = format.extension();
    let filename = Some(format!("pasted-{}.{ext}", index + 1));
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&image.bytes);
    let attachment = ImageAttachment {
        media_type: media_type.to_string(),
        data_base64,
        filename,
    };
    let preview = Arc::new(Image {
        format,
        bytes: image.bytes,
        id,
    });
    Ok(PendingImage {
        id,
        attachment,
        preview,
    })
}

fn decode_attachment_preview(att: &ImageAttachment) -> Option<Arc<Image>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(att.data_base64.trim())
        .ok()?;
    let format = ImageFormat::from_mime_type(&att.media_type)
        .or_else(|| detect_image_format(None, &bytes).map(|(f, _)| f))?;
    let id = attachment_cache_key(att);
    Some(Arc::new(Image { format, bytes, id }))
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

fn ease_in_quad(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t
}

fn anim_progress(started: Option<Instant>, duration_ms: f32) -> f32 {
    match started {
        Some(t0) => ease_out_cubic((t0.elapsed().as_secs_f32() * 1000.0) / duration_ms),
        None => 1.0,
    }
}

fn parse_hex_color(s: &str) -> Option<u32> {
    let trimmed = s.trim().trim_start_matches('#');
    if trimmed.len() == 6 {
        u32::from_str_radix(trimmed, 16).ok()
    } else {
        None
    }
}

fn peer_accent_from_id(id: &WhaleId) -> u32 {
    const PALETTE: [u32; 6] = [0x34d399, 0x38bdf8, 0xa78bfa, 0xfbbf24, 0xf472b6, 0x2dd4bf];
    let hash = id
        .0
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
    PALETTE[hash % PALETTE.len()]
}

fn take_chars(s: &str, count: usize) -> String {
    s.chars().take(count).collect()
}

/// Two-phase title rewrite animation: smoothly erases the old title right-to-left,
/// then types the new title left-to-right with a sweeping accent caret.
struct TitleRewriteAnim {
    old_chars: Vec<char>,
    new_chars: Vec<char>,
    started_at: Instant,
    erase_ms: f32,
    type_ms: f32,
}

impl TitleRewriteAnim {
    fn new(old_title: &str, new_title: &str) -> Self {
        let old_chars: Vec<char> = old_title.chars().collect();
        let new_chars: Vec<char> = new_title.chars().collect();
        let erase_ms = (old_chars.len() as f32 * 10.0).clamp(160.0, 280.0);
        let type_ms = (new_chars.len() as f32 * 12.0).clamp(200.0, 380.0);
        Self {
            old_chars,
            new_chars,
            started_at: Instant::now(),
            erase_ms,
            type_ms,
        }
    }

    fn is_done(&self) -> bool {
        self.started_at.elapsed().as_secs_f32() * 1000.0 >= self.erase_ms + self.type_ms + 80.0
    }

    /// Returns `(visible_text, show_caret, is_typing_phase)`.
    fn sample(&self) -> (String, bool, bool) {
        let elapsed_ms = self.started_at.elapsed().as_secs_f32() * 1000.0;
        if elapsed_ms < self.erase_ms {
            let p = ease_in_quad(elapsed_ms / self.erase_ms);
            let keep = ((1.0 - p) * self.old_chars.len() as f32).round() as usize;
            let text: String = self.old_chars.iter().take(keep).collect();
            (text, true, false)
        } else if elapsed_ms < self.erase_ms + self.type_ms {
            let p = ease_out_cubic((elapsed_ms - self.erase_ms) / self.type_ms);
            let show = (p * self.new_chars.len() as f32).round() as usize;
            let text: String = self.new_chars.iter().take(show).collect();
            (text, true, true)
        } else {
            let text: String = self.new_chars.iter().collect();
            (text, false, true)
        }
    }
}

struct LiveToolEntry {
    call: ToolCall,
    result: Option<ToolResult>,
    started_at: Instant,
    completed_at: Option<Instant>,
}

struct ActiveStreamState {
    thread_id: ThreadId,
    started_at: Instant,
    reasoning_full: String,
    reasoning_shown_chars: usize,
    content_full: String,
    content_shown_chars: usize,
    live_tools: Vec<LiveToolEntry>,
    reasoning_expanded: bool,
    rx: mpsc::Receiver<TurnStreamChunk>,
}

impl ActiveStreamState {
    fn drain_and_advance(&mut self) -> (bool, Option<ThreadSummary>, bool) {
        let mut changed = false;
        let mut title_updated: Option<ThreadSummary> = None;
        let mut title_generating = false;

        while let Ok(chunk) = self.rx.try_recv() {
            changed = true;
            match chunk {
                TurnStreamChunk::StepStarted { step } => {
                    if step > 0 && !self.reasoning_full.is_empty() && !self.reasoning_full.ends_with("\n\n") {
                        self.reasoning_full.push_str("\n\n");
                    }
                }
                TurnStreamChunk::ReasoningDelta(delta) => {
                    self.reasoning_full.push_str(&delta);
                }
                TurnStreamChunk::ContentDelta(delta) => {
                    self.content_full.push_str(&delta);
                }
                TurnStreamChunk::ToolInvoked(call) => {
                    self.live_tools.push(LiveToolEntry {
                        call,
                        result: None,
                        started_at: Instant::now(),
                        completed_at: None,
                    });
                }
                TurnStreamChunk::ToolCompleted(res) => {
                    if let Some(entry) = self
                        .live_tools
                        .iter_mut()
                        .rev()
                        .find(|t| t.call.id == res.tool_call_id && t.result.is_none())
                    {
                        entry.result = Some(res);
                        entry.completed_at = Some(Instant::now());
                    }
                }
                TurnStreamChunk::TitleGenerating => {
                    title_generating = true;
                }
                TurnStreamChunk::TitleUpdated(summary) => {
                    title_updated = Some(summary);
                }
            }
        }

        let r_total = self.reasoning_full.chars().count();
        if self.reasoning_shown_chars < r_total {
            let rem = r_total - self.reasoning_shown_chars;
            let step = ((rem / 4).max(3)).min(rem);
            self.reasoning_shown_chars += step;
            changed = true;
        }

        let c_total = self.content_full.chars().count();
        if self.content_shown_chars < c_total {
            let rem = c_total - self.content_shown_chars;
            let step = ((rem / 5).max(2)).min(rem);
            self.content_shown_chars += step;
            changed = true;
        }

        (changed, title_updated, title_generating)
    }
}

pub struct DiveApp {
    focus_handle: FocusHandle,
    ipc: IpcClient,
    managed_daemon: Option<Child>,

    // Navigation & preferences
    settings_open: Option<SettingsTab>,
    sidebar_open: bool,
    sidebar_width_px: f32,
    sidebar_anim: Option<(f32, f32, Instant)>,
    sidebar_view_mode: SidebarViewMode,
    collapsed_projects: HashSet<String>,
    show_archived: bool,
    thread_menu: Option<(ThreadId, MenuAnchor)>,
    thread_menu_y: f32,
    composer_popover: Option<ComposerPopover>,
    project_menu_open: bool,
    renaming_thread: Option<ThreadId>,
    generating_title: Option<ThreadId>,
    message_style: MessageStyle,
    expand_reasoning_by_default: bool,
    expanded_items: HashSet<usize>,
    scroll_handle: ScrollHandle,

    // Live daemon state via dive-proto IPC
    daemon_online: bool,
    initial_sync_done: bool,
    loading_thread: Option<ThreadId>,
    profile: Option<WhaleProfile>,
    islands: Vec<IslandEndpoint>,
    presence: Vec<PresenceEvent>,
    threads: Vec<ThreadSummary>,
    active_thread: Option<ThreadId>,
    events: Vec<ThreadEvent>,
    peers: Vec<CapabilityGrant>,
    approvals: Vec<(ApprovalRequest, ApprovalDecision)>,
    runtime_settings: RuntimeSettingsSnapshot,
    editing_provider_id: Option<String>,
    editing_provider_protocol: ProviderProtocol,
    editing_provider_preset_id: Option<String>,
    provider_preset_filter: ProviderPresetFilter,
    fetching_provider_models: bool,
    discovered_models: Vec<String>,

    // Real-time streaming & 60fps micro-interaction state
    streaming: Option<ActiveStreamState>,
    active_stream_cancel: Option<Arc<AtomicBool>>,
    title_anims: HashMap<ThreadId, TitleRewriteAnim>,
    modal_opened_at: Option<Instant>,
    popover_opened_at: Option<Instant>,
    project_menu_opened_at: Option<Instant>,
    menu_opened_at: Option<Instant>,
    toast_shown_at: Option<Instant>,
    anim_epoch: Instant,
    anim_loop_active: bool,

    // Interactive native macOS IME inputs
    prompt_input: Entity<TextInput>,
    sidebar_search_input: Entity<TextInput>,
    sidebar_search_query: String,
    rename_input: Entity<TextInput>,
    peer_input: Entity<TextInput>,
    provider_name_input: Entity<TextInput>,
    api_key_input: Entity<TextInput>,
    base_url_input: Entity<TextInput>,
    model_input: Entity<TextInput>,

    // Multimodal image attachments & preview cache
    pending_images: Vec<PendingImage>,
    image_preview_cache: HashMap<u64, Arc<Image>>,
    lightbox_image: Option<(Arc<Image>, Option<String>)>,
    next_image_id: u64,

    // Message hover actions (Copy + Timestamp) & right-edge turn minimap
    hovered_thread: Option<ThreadId>,
    hovered_message: Option<usize>,
    copied_message: Option<(usize, Instant)>,
    hovered_nav_turn: Option<usize>,
    last_jumped_turn: Option<usize>,

    // Customizable keybindings
    keybindings: KeybindingStore,
    recording_keybinding: Option<KeybindingAction>,

    // Bottom Terminal Panel (⌘J)
    terminal_open: bool,
    terminal_cwd: PathBuf,
    terminal_entries: Vec<TerminalEntry>,
    terminal_history: Vec<String>,
    terminal_history_idx: Option<usize>,
    terminal_input: Entity<TextInput>,
    terminal_scroll: ScrollHandle,
    terminal_rx: Option<mpsc::Receiver<TerminalEvent>>,
    terminal_running_pid: Option<u32>,

    // Right Side Panel (Git Changes & Session Activity)
    side_panel_open: bool,
    side_panel_tab: SidePanelTab,
    git_branch: Option<String>,
    git_changes: Vec<GitChangedFile>,
    selected_diff_file: Option<String>,
    selected_diff_text: String,
    loading_git_changes: bool,
    loading_git_diff: bool,

    // Composer autocomplete (@ files, $ skills, / commands)
    composer_trigger: Option<ActiveTrigger>,
    composer_candidates: Vec<CompletionCandidate>,
    composer_selected_idx: usize,
    project_files_cache: Vec<String>,
    project_files_root: Option<PathBuf>,
    skills_cache: Vec<SkillEntry>,

    auto_start_attempted: bool,
    llm_synced_once: bool,
    sending_prompt: bool,
    toast: Option<(SharedString, bool)>,
}

impl Drop for DiveApp {
    fn drop(&mut self) {
        if let Some(mut child) = self.managed_daemon.take() {
            let _ = child.kill();
        }
    }
}

impl Focusable for DiveApp {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl DiveApp {
    pub fn new(
        ipc: IpcClient,
        keybindings: KeybindingStore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prompt_input = cx.new(|cx| {
            TextInput::new("Ask anything. @ files, $ skills, / commands", cx)
                .borderless()
                .allow_empty_submit()
        });
        let terminal_input = cx.new(|cx| {
            TextInput::new("Run command in project directory...", cx)
                .borderless()
                .compact()
        });
        let sidebar_search_input = cx.new(|cx| {
            TextInput::new("Search", cx)
                .borderless()
                .compact()
                .allow_empty_submit()
        });
        let rename_input = cx.new(|cx| TextInput::new("Enter session title...", cx));
        let peer_input = cx.new(|cx| TextInput::new("Paste peer WhaleId (64-char hex)...", cx));
        let provider_name_input = cx.new(|cx| TextInput::new("e.g. DeepSeek, Local vLLM, OpenRouter", cx));
        let api_key_input = cx.new(|cx| TextInput::new("sk-... (leave blank to keep saved key)", cx));
        let base_url_input = cx.new(|cx| {
            let mut input = TextInput::new("https://api.deepseek.com/v1", cx);
            input.set_text("https://api.deepseek.com/v1", window, cx);
            input
        });
        let model_input = cx.new(|cx| {
            let mut input = TextInput::new("deepseek-reasoner, deepseek-chat", cx);
            input.set_text("deepseek-reasoner, deepseek-chat", window, cx);
            input
        });

        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _input, ev: &InputSubmitEvent, window, cx| {
                this.handle_prompt_submit(ev.text.clone(), window, cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _input, ev: &InputChangedEvent, _window, cx| {
                this.update_composer_autocomplete(&ev.text, cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _input, ev: &InputNavEvent, window, cx| {
                this.handle_composer_nav(ev.key, window, cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _input, ev: &InputPasteImageEvent, _window, cx| {
                this.handle_pasted_images(ev.images.clone(), ev.paths.clone(), cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, _input, ev: &InputChangedEvent, _window, cx| {
                this.sidebar_search_query = ev.text.clone();
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, _input, ev: &InputSubmitEvent, window, cx| {
                let q = ev.text.trim().to_ascii_lowercase();
                if let Some(tid) = this
                    .threads
                    .iter()
                    .find(|t| {
                        !t.archived
                            && (q.is_empty()
                                || thread_matches_search_query(
                                    t,
                                    &this.runtime_settings.projects,
                                    &q,
                                ))
                    })
                    .or_else(|| {
                        this.threads.iter().find(|t| {
                            q.is_empty()
                                || thread_matches_search_query(
                                    t,
                                    &this.runtime_settings.projects,
                                    &q,
                                )
                        })
                    })
                    .map(|t| t.id)
                {
                    this.select_thread(tid, cx);
                    this.focus_prompt(window, cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &rename_input,
            window,
            |this, _input, ev: &InputSubmitEvent, window, cx| {
                this.commit_rename(ev.text.clone(), window, cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &terminal_input,
            window,
            |this, _input, ev: &InputSubmitEvent, window, cx| {
                this.run_terminal_command(ev.text.clone(), window, cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &terminal_input,
            window,
            |this, _input, ev: &InputNavEvent, window, cx| {
                this.handle_terminal_history_nav(ev.key, window, cx);
            },
        )
        .detach();

        let initial_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

        let mut app = Self {
            focus_handle: cx.focus_handle(),
            ipc,
            managed_daemon: None,
            settings_open: None,
            sidebar_open: true,
            sidebar_width_px: SIDEBAR_FULL_WIDTH,
            sidebar_anim: None,
            sidebar_view_mode: SidebarViewMode::Projects,
            collapsed_projects: HashSet::new(),
            show_archived: false,
            thread_menu: None,
            thread_menu_y: 86.0,
            composer_popover: None,
            project_menu_open: false,
            renaming_thread: None,
            generating_title: None,
            message_style: MessageStyle::Subtle,
            expand_reasoning_by_default: false,
            expanded_items: HashSet::new(),
            scroll_handle: ScrollHandle::new(),
            daemon_online: false,
            initial_sync_done: false,
            loading_thread: None,
            profile: None,
            islands: vec![],
            presence: vec![],
            threads: vec![],
            active_thread: None,
            events: vec![],
            peers: vec![],
            approvals: vec![],
            runtime_settings: default_runtime_settings(),
            editing_provider_id: None,
            editing_provider_protocol: ProviderProtocol::OpenAiCompatible,
            editing_provider_preset_id: None,
            provider_preset_filter: ProviderPresetFilter::All,
            fetching_provider_models: false,
            discovered_models: Vec::new(),
            streaming: None,
            active_stream_cancel: None,
            title_anims: HashMap::new(),
            modal_opened_at: None,
            popover_opened_at: None,
            project_menu_opened_at: None,
            menu_opened_at: None,
            toast_shown_at: None,
            anim_epoch: Instant::now(),
            anim_loop_active: false,
            prompt_input,
            sidebar_search_input,
            sidebar_search_query: String::new(),
            rename_input,
            peer_input,
            provider_name_input,
            api_key_input,
            base_url_input,
            model_input,
            pending_images: Vec::new(),
            image_preview_cache: HashMap::new(),
            lightbox_image: None,
            next_image_id: 1,
            hovered_thread: None,
            hovered_message: None,
            copied_message: None,
            hovered_nav_turn: None,
            last_jumped_turn: None,
            keybindings,
            recording_keybinding: None,
            terminal_open: false,
            terminal_cwd: initial_cwd,
            terminal_entries: Vec::new(),
            terminal_history: Vec::new(),
            terminal_history_idx: None,
            terminal_input,
            terminal_scroll: ScrollHandle::new(),
            terminal_rx: None,
            terminal_running_pid: None,
            side_panel_open: false,
            side_panel_tab: SidePanelTab::Changes,
            git_branch: None,
            git_changes: Vec::new(),
            selected_diff_file: None,
            selected_diff_text: String::new(),
            loading_git_changes: false,
            loading_git_diff: false,
            composer_trigger: None,
            composer_candidates: Vec::new(),
            composer_selected_idx: 0,
            project_files_cache: Vec::new(),
            project_files_root: None,
            skills_cache: discover_skills(None),
            auto_start_attempted: false,
            llm_synced_once: false,
            sending_prompt: false,
            toast: None,
        };

        app.ensure_anim_loop(cx);
        app.start_sync_loop(cx);
        app.refresh_from_daemon(cx);
        app
    }

    pub fn focus_prompt(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.prompt_input.focus_handle(cx), cx);
    }

    fn on_new_thread(&mut self, _: &NewThread, window: &mut Window, cx: &mut Context<Self>) {
        self.create_new_thread(cx);
        self.focus_prompt(window, cx);
    }

    fn focus_session_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sidebar_open {
            self.set_sidebar_open(true, cx);
        }
        window.focus(&self.sidebar_search_input.focus_handle(cx), cx);
        cx.notify();
    }

    fn clear_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_search_query.clear();
        self.sidebar_search_input
            .update(cx, |input, cx| input.clear(window, cx));
        cx.notify();
    }

    fn on_focus_session_search(
        &mut self,
        _: &FocusSessionSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_session_search(window, cx);
    }

    fn set_settings_open(&mut self, tab: Option<SettingsTab>, cx: &mut Context<Self>) {
        let was_open = self.settings_open.is_some();
        self.settings_open = tab;
        if tab != Some(SettingsTab::Keybindings) {
            self.recording_keybinding = None;
        }
        if tab.is_some() && !was_open {
            self.modal_opened_at = Some(Instant::now());
            self.ensure_anim_loop(cx);
        } else if tab.is_none() {
            self.modal_opened_at = None;
        }
        cx.notify();
    }

    fn set_sidebar_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sidebar_open == open {
            return;
        }
        self.sidebar_open = open;
        let target = if open { SIDEBAR_FULL_WIDTH } else { 0.0 };
        self.sidebar_anim = Some((self.sidebar_width_px, target, Instant::now()));
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    fn show_toast(&mut self, msg: impl Into<SharedString>, is_err: bool, cx: &mut Context<Self>) {
        self.toast = Some((msg.into(), is_err));
        self.toast_shown_at = Some(Instant::now());
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    fn start_title_animation(&mut self, thread_id: ThreadId, old_title: &str, new_title: &str, cx: &mut Context<Self>) {
        if old_title != new_title && !new_title.trim().is_empty() {
            self.title_anims
                .insert(thread_id, TitleRewriteAnim::new(old_title, new_title));
            self.ensure_anim_loop(cx);
        }
    }

    fn rendered_title(&self, thread_id: ThreadId, fallback: &str) -> (String, bool, bool) {
        if let Some(anim) = self.title_anims.get(&thread_id) {
            anim.sample()
        } else {
            (fallback.to_string(), false, false)
        }
    }

    fn has_active_animations(&self) -> bool {
        if self.streaming.is_some()
            || !self.title_anims.is_empty()
            || self.generating_title.is_some()
            || self.sidebar_anim.is_some()
            || self.loading_thread.is_some()
            || self.fetching_provider_models
            || self.terminal_rx.is_some()
            || self.loading_git_changes
            || self.loading_git_diff
            || self.copied_message.is_some()
            || !self.initial_sync_done
        {
            return true;
        }
        if let Some(t) = self.modal_opened_at {
            if t.elapsed() < Duration::from_millis(200) {
                return true;
            }
        }
        if let Some(t) = self.popover_opened_at {
            if t.elapsed() < Duration::from_millis(160) {
                return true;
            }
        }
        if let Some(t) = self.project_menu_opened_at {
            if t.elapsed() < Duration::from_millis(160) {
                return true;
            }
        }
        if let Some(t) = self.menu_opened_at {
            if t.elapsed() < Duration::from_millis(160) {
                return true;
            }
        }
        if let (Some((_, is_err)), Some(t)) = (&self.toast, self.toast_shown_at) {
            if !is_err || t.elapsed() < Duration::from_millis(180) {
                return true;
            }
        }
        false
    }

    fn ensure_anim_loop(&mut self, cx: &mut Context<Self>) {
        if self.anim_loop_active {
            return;
        }
        self.anim_loop_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let keep_going = this.update(cx, |app, cx| {
                    app.tick_animations(cx);
                    let active = app.has_active_animations();
                    if !active {
                        app.anim_loop_active = false;
                    }
                    cx.notify();
                    active
                });
                match keep_going {
                    Ok(true) => {}
                    _ => break,
                }
            }
        })
        .detach();
    }

    fn tick_animations(&mut self, cx: &mut Context<Self>) {
        // 1. Drain live streaming chunks and smoothly reveal buffered tokens.
        let mut streamed_title_update: Option<ThreadSummary> = None;
        let mut streamed_title_gen: Option<ThreadId> = None;
        let mut stream_advanced = false;
        if let Some(stream) = &mut self.streaming {
            let (changed, title_upd, title_gen) = stream.drain_and_advance();
            stream_advanced = changed;
            streamed_title_update = title_upd;
            if title_gen {
                streamed_title_gen = Some(stream.thread_id);
            }
        }
        if let Some(tid) = streamed_title_gen {
            self.generating_title = Some(tid);
        }
        if let Some(updated) = streamed_title_update {
            self.generating_title = None;
            self.replace_thread_summary_animated(updated, cx);
        }
        if stream_advanced {
            self.scroll_handle.scroll_to_bottom();
        }

        // 2. Expire finished title erase-and-retype animations.
        self.title_anims.retain(|_, anim| !anim.is_done());

        // 3. Interpolate sidebar width smoothly.
        if let Some((from, to, started)) = self.sidebar_anim {
            let p = ease_out_cubic((started.elapsed().as_secs_f32() * 1000.0) / 160.0);
            self.sidebar_width_px = from + (to - from) * p;
            if p >= 1.0 {
                self.sidebar_width_px = to;
                self.sidebar_anim = None;
            }
        }

        // 4. Auto-dismiss non-error confirmation toasts after 3.3s.
        if let (Some((_, false)), Some(shown_at)) = (&self.toast, self.toast_shown_at) {
            if shown_at.elapsed() >= Duration::from_millis(3300) {
                self.toast = None;
                self.toast_shown_at = None;
            }
        }

        // 5. Expire inline "Copied" message feedback after 1.6s.
        if let Some((_, copied_at)) = self.copied_message {
            if copied_at.elapsed() >= Duration::from_millis(1600) {
                self.copied_message = None;
            }
        }

        // 6. Drain live output events from the embedded bottom terminal.
        let mut term_done = false;
        let mut term_grew = false;
        if let Some(rx) = &self.terminal_rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    TerminalEvent::Output(chunk) => {
                        if let Some(last) = self.terminal_entries.last_mut() {
                            last.output.push_str(&chunk);
                            if last.output.len() > 64_000 {
                                let trim_at = last.output.len() - 48_000;
                                if let Some(nl) = last.output[trim_at..].find('\n') {
                                    last.output.drain(..trim_at + nl + 1);
                                }
                            }
                            term_grew = true;
                        }
                    }
                    TerminalEvent::Cwd(new_dir) => {
                        if new_dir.is_dir() {
                            self.terminal_cwd = new_dir;
                        }
                    }
                    TerminalEvent::Finished(code) => {
                        if let Some(last) = self.terminal_entries.last_mut() {
                            last.running = false;
                            last.exit_code = code;
                        }
                        self.terminal_running_pid = None;
                        term_done = true;
                        term_grew = true;
                    }
                }
            }
        }
        if term_done {
            self.terminal_rx = None;
            if self.side_panel_open && self.side_panel_tab == SidePanelTab::Changes {
                self.refresh_git_changes(cx);
            }
        }
        if term_grew {
            self.terminal_scroll.scroll_to_bottom();
        }
    }

    fn effective_project_dir(&self) -> Option<PathBuf> {
        if let Some(tid) = self.active_thread {
            if let Some(wt) = self
                .threads
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| t.worktree.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let p = PathBuf::from(wt);
                if p.is_dir() {
                    return Some(p);
                }
            }
        }
        self.active_project()
            .map(|p| PathBuf::from(&p.path))
            .filter(|p| p.is_dir())
    }

    fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_open = !self.terminal_open;
        if self.terminal_open {
            if let Some(proj_dir) = self.effective_project_dir() {
                if self.terminal_entries.is_empty() {
                    self.terminal_cwd = proj_dir;
                }
            }
            window.focus(&self.terminal_input.focus_handle(cx), cx);
        } else {
            self.focus_prompt(window, cx);
        }
        cx.notify();
    }

    fn on_toggle_terminal(
        &mut self,
        _: &ToggleTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording_keybinding.is_some() {
            return;
        }
        self.toggle_terminal(window, cx);
    }

    fn handle_terminal_history_nav(
        &mut self,
        key: InputNavKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal_history.is_empty() {
            return;
        }
        match key {
            InputNavKey::Up => {
                let next_idx = match self.terminal_history_idx {
                    None => self.terminal_history.len() - 1,
                    Some(i) => i.saturating_sub(1),
                };
                self.terminal_history_idx = Some(next_idx);
                let cmd = self.terminal_history[next_idx].clone();
                self.terminal_input
                    .update(cx, |input, cx| input.set_text(cmd, window, cx));
            }
            InputNavKey::Down => {
                let Some(curr) = self.terminal_history_idx else {
                    return;
                };
                if curr + 1 < self.terminal_history.len() {
                    let next_idx = curr + 1;
                    self.terminal_history_idx = Some(next_idx);
                    let cmd = self.terminal_history[next_idx].clone();
                    self.terminal_input
                        .update(cx, |input, cx| input.set_text(cmd, window, cx));
                } else {
                    self.terminal_history_idx = None;
                    self.terminal_input
                        .update(cx, |input, cx| input.clear(window, cx));
                }
            }
            InputNavKey::Tab => {}
        }
    }

    fn run_terminal_command(&mut self, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = raw.trim().to_string();
        if cmd.is_empty() {
            return;
        }
        self.terminal_input
            .update(cx, |input, cx| input.clear(window, cx));
        if self.terminal_history.last().map(String::as_str) != Some(cmd.as_str()) {
            self.terminal_history.push(cmd.clone());
            if self.terminal_history.len() > 100 {
                let drain = self.terminal_history.len() - 100;
                self.terminal_history.drain(..drain);
            }
        }
        self.terminal_history_idx = None;

        if cmd == "clear" {
            self.terminal_entries.clear();
            cx.notify();
            return;
        }

        if self.terminal_rx.is_some() {
            self.show_toast("A terminal command is already running. Stop it first.", true, cx);
            return;
        }

        let cwd = if self.terminal_cwd.is_dir() {
            self.terminal_cwd.clone()
        } else {
            self.effective_project_dir()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        };
        let cwd_display = shorten_home_path(&cwd.to_string_lossy());

        self.terminal_entries.push(TerminalEntry {
            command: cmd.clone(),
            cwd_display,
            output: String::new(),
            exit_code: None,
            running: true,
        });
        if self.terminal_entries.len() > 80 {
            let drain = self.terminal_entries.len() - 80;
            self.terminal_entries.drain(..drain);
        }

        let (tx, rx) = mpsc::channel::<TerminalEvent>();
        self.terminal_rx = Some(rx);
        self.terminal_scroll.scroll_to_bottom();
        self.ensure_anim_loop(cx);

        // Wrap command with newlines so trailing `# comments` inside `cmd` never comment out `}`.
        let sentinel = "__DIVE_TERM_PWD__";
        let wrapped = format!(
            "{{\n{cmd}\n}} 2>&1\n__dive_ec=$?\nprintf '\\n{sentinel}%s\\n' \"$PWD\"\nexit $__dive_ec"
        );
        let child_res = Command::new("/bin/zsh")
            .arg("-lc")
            .arg(&wrapped)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();

        match child_res {
            Ok(mut child) => {
                self.terminal_running_pid = Some(child.id());
                let stdout = child.stdout.take();
                std::thread::spawn(move || {
                    if let Some(out) = stdout {
                        let reader = BufReader::new(out);
                        for line in reader.lines() {
                            let Ok(line) = line else {
                                break;
                            };
                            if let Some(rest) = line.strip_prefix(sentinel) {
                                let _ = tx.send(TerminalEvent::Cwd(PathBuf::from(rest.trim())));
                            } else {
                                let mut chunk = line;
                                chunk.push('\n');
                                let _ = tx.send(TerminalEvent::Output(chunk));
                            }
                        }
                    }
                    let code = child.wait().ok().and_then(|s| s.code());
                    let _ = tx.send(TerminalEvent::Finished(code));
                });
            }
            Err(err) => {
                if let Some(last) = self.terminal_entries.last_mut() {
                    last.output = format!("Failed to spawn shell: {err}\n");
                    last.running = false;
                    last.exit_code = Some(1);
                }
                self.terminal_rx = None;
                self.terminal_running_pid = None;
            }
        }
        cx.notify();
    }

    fn stop_terminal_command(&mut self, cx: &mut Context<Self>) {
        if let Some(pid) = self.terminal_running_pid.take() {
            let pid_s = pid.to_string();
            let _ = Command::new("pkill").args(["-TERM", "-P", &pid_s]).status();
            let _ = Command::new("kill").args(["-TERM", &pid_s]).status();
            if let Some(last) = self.terminal_entries.last_mut() {
                last.output.push_str("\n^C (terminated)\n");
                last.running = false;
                last.exit_code = Some(130);
            }
            self.terminal_rx = None;
            cx.notify();
        }
    }

    fn toggle_side_panel(&mut self, cx: &mut Context<Self>) {
        self.side_panel_open = !self.side_panel_open;
        if self.side_panel_open && self.side_panel_tab == SidePanelTab::Changes {
            self.refresh_git_changes(cx);
        }
        cx.notify();
    }

    fn on_toggle_side_panel(
        &mut self,
        _: &ToggleSidePanel,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording_keybinding.is_some() {
            return;
        }
        self.toggle_side_panel(cx);
    }

    fn refresh_git_changes(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.effective_project_dir() else {
            self.git_branch = None;
            self.git_changes.clear();
            self.selected_diff_file = None;
            self.selected_diff_text.clear();
            self.loading_git_changes = false;
            cx.notify();
            return;
        };

        self.loading_git_changes = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        let prev_selected = self.selected_diff_file.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let branch = Command::new("git")
                        .args(["rev-parse", "--abbrev-ref", "HEAD"])
                        .current_dir(&root)
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .filter(|s| !s.is_empty());

                    let status_out = Command::new("git")
                        .args(["status", "--porcelain=v1", "-uall"])
                        .current_dir(&root)
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                        .unwrap_or_default();

                    let mut numstat_map: HashMap<String, (usize, usize)> = HashMap::new();
                    for args in [&["diff", "--numstat"][..], &["diff", "--cached", "--numstat"][..]] {
                        if let Ok(out) = Command::new("git").args(args).current_dir(&root).output() {
                            if out.status.success() {
                                for line in String::from_utf8_lossy(&out.stdout).lines() {
                                    let parts: Vec<&str> = line.split('\t').collect();
                                    if parts.len() >= 3 {
                                        let add = parts[0].parse::<usize>().unwrap_or(0);
                                        let del = parts[1].parse::<usize>().unwrap_or(0);
                                        let entry =
                                            numstat_map.entry(parts[2].to_string()).or_default();
                                        entry.0 += add;
                                        entry.1 += del;
                                    }
                                }
                            }
                        }
                    }

                    let mut files = Vec::new();
                    for line in status_out.lines() {
                        if line.len() < 4 {
                            continue;
                        }
                        let code = line[..2].trim().to_string();
                        let raw_path = line[3..].trim();
                        let path = raw_path
                            .rsplit(" -> ")
                            .next()
                            .unwrap_or(raw_path)
                            .trim_matches('"')
                            .to_string();
                        let (added, removed) = numstat_map.get(&path).copied().unwrap_or((0, 0));
                        files.push(GitChangedFile {
                            status: if code.is_empty() { "M".into() } else { code },
                            path,
                            added,
                            removed,
                        });
                    }
                    (branch, files)
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                app.loading_git_changes = false;
                app.git_branch = result.0;
                app.git_changes = result.1;
                let next_sel = prev_selected
                    .filter(|p| app.git_changes.iter().any(|f| &f.path == p))
                    .or_else(|| app.git_changes.first().map(|f| f.path.clone()));
                if let Some(file) = next_sel {
                    app.load_git_file_diff(file, cx);
                } else {
                    app.selected_diff_file = None;
                    app.selected_diff_text.clear();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn load_git_file_diff(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(root) = self.effective_project_dir() else {
            return;
        };
        let is_untracked = self
            .git_changes
            .iter()
            .find(|f| f.path == path)
            .is_some_and(|f| f.status == "??");
        self.selected_diff_file = Some(path.clone());
        self.loading_git_diff = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        let target_path = path.clone();
        cx.spawn(async move |this, cx| {
            let diff_text = cx
                .background_executor()
                .spawn(async move {
                    if is_untracked {
                        let full = root.join(&target_path);
                        match std::fs::read_to_string(&full) {
                            Ok(content) => {
                                let mut out = format!("--- /dev/null\n+++ b/{target_path}\n");
                                for line in content.lines().take(240) {
                                    out.push('+');
                                    out.push_str(line);
                                    out.push('\n');
                                }
                                if content.lines().count() > 240 {
                                    out.push_str("... (truncated)\n");
                                }
                                out
                            }
                            Err(e) => format!("(binary or unreadable file: {e})"),
                        }
                    } else {
                        let unstaged = Command::new("git")
                            .args(["diff", "--no-color", "--", &target_path])
                            .current_dir(&root)
                            .output()
                            .ok()
                            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                            .unwrap_or_default();
                        if !unstaged.trim().is_empty() {
                            unstaged
                        } else {
                            Command::new("git")
                                .args(["diff", "--cached", "--no-color", "--", &target_path])
                                .current_dir(&root)
                                .output()
                                .ok()
                                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| "(no textual diff)".into())
                        }
                    }
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                if app.selected_diff_file.as_deref() == Some(path.as_str()) {
                    app.selected_diff_text = diff_text;
                    app.loading_git_diff = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn copy_message_content(&mut self, idx: usize, content: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(content));
        self.copied_message = Some((idx, Instant::now()));
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    fn jump_to_event_index(&mut self, event_idx: usize, turn_idx: usize, cx: &mut Context<Self>) {
        self.last_jumped_turn = Some(turn_idx);
        self.scroll_handle.scroll_to_top_of_item(event_idx);
        cx.notify();
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.recording_keybinding else {
            return;
        };
        if ev.keystroke.key.eq_ignore_ascii_case("escape") {
            self.recording_keybinding = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(spec) = keystroke_from_key_down(ev) {
            self.keybindings.set_binding(action, spec.clone());
            self.recording_keybinding = None;
            cx.stop_propagation();
            self.apply_keybindings_live(cx);
            self.show_toast(
                format!(
                    "Shortcut for \"{}\" set to {}.",
                    action.label(),
                    format_keystroke_display(&spec)
                ),
                false,
                cx,
            );
        }
    }

    fn apply_keybindings_live(&self, cx: &mut Context<Self>) {
        let kb = self.keybindings.clone();
        cx.defer(move |cx| {
            kb.apply_all(cx);
        });
    }

    fn reset_keybinding(&mut self, action: KeybindingAction, cx: &mut Context<Self>) {
        self.keybindings.reset_binding(action);
        self.recording_keybinding = None;
        self.apply_keybindings_live(cx);
        self.show_toast(
            format!("Reset \"{}\" to default.", action.label()),
            false,
            cx,
        );
    }

    fn reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        self.keybindings.reset_all();
        self.recording_keybinding = None;
        self.apply_keybindings_live(cx);
        self.show_toast("All shortcuts reset to defaults.", false, cx);
    }

    fn on_toggle_settings(&mut self, _: &ToggleSettings, _window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.settings_open {
            None => Some(SettingsTab::General),
            Some(_) => None,
        };
        self.set_settings_open(next, cx);
    }

    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _window: &mut Window, cx: &mut Context<Self>) {
        self.set_sidebar_open(!self.sidebar_open, cx);
    }

    fn on_focus_composer(&mut self, _: &FocusComposer, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = None;
        self.focus_prompt(window, cx);
        cx.notify();
    }

    fn on_toggle_message_style(
        &mut self,
        _: &ToggleMessageStyle,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.message_style = match self.message_style {
            MessageStyle::Standard => MessageStyle::Subtle,
            MessageStyle::Subtle => MessageStyle::Standard,
        };
        cx.notify();
    }

    fn on_escape(&mut self, _: &EscapeAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_trigger.is_some() {
            self.composer_trigger = None;
            self.composer_candidates.clear();
            self.composer_selected_idx = 0;
            cx.notify();
        } else if self.recording_keybinding.is_some() {
            self.recording_keybinding = None;
            cx.notify();
        } else if self.lightbox_image.is_some() {
            self.lightbox_image = None;
            cx.notify();
        } else if self.project_menu_open {
            self.project_menu_open = false;
            self.project_menu_opened_at = None;
            cx.notify();
        } else if self.composer_popover.is_some() {
            self.composer_popover = None;
            cx.notify();
        } else if self.thread_menu.is_some() {
            self.thread_menu = None;
            cx.notify();
        } else if self.renaming_thread.is_some() {
            self.renaming_thread = None;
            self.focus_prompt(window, cx);
            cx.notify();
        } else if self.settings_open.is_some() {
            self.settings_open = None;
            self.focus_prompt(window, cx);
            cx.notify();
        } else if !self.sidebar_search_query.is_empty()
            || self.sidebar_search_input.focus_handle(cx).is_focused(window)
        {
            self.clear_sidebar_search(window, cx);
            self.focus_prompt(window, cx);
        } else if self.toast.is_some() {
            self.toast = None;
            cx.notify();
        }
    }

    fn cycle_thread(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible: Vec<ThreadId> = self
            .threads
            .iter()
            .filter(|t| !t.archived)
            .map(|t| t.id)
            .collect();
        if visible.is_empty() {
            return;
        }
        let len = visible.len() as isize;
        let current_idx = self
            .active_thread
            .and_then(|id| visible.iter().position(|t| *t == id))
            .unwrap_or(0) as isize;
        let next_idx = (current_idx + delta).rem_euclid(len) as usize;
        self.select_thread(visible[next_idx], cx);
    }

    fn on_prev_thread(&mut self, _: &PrevThread, _window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread(-1, cx);
    }

    fn on_next_thread(&mut self, _: &NextThread, _window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread(1, cx);
    }

    fn select_slot(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.settings_open.is_some() {
            let tab = match idx {
                0 => SettingsTab::General,
                1 => SettingsTab::Keybindings,
                2 => SettingsTab::Models,
                _ => SettingsTab::Ocean,
            };
            self.settings_open = Some(tab);
            cx.notify();
        } else {
            let visible: Vec<ThreadId> = self
                .threads
                .iter()
                .filter(|t| !t.archived)
                .map(|t| t.id)
                .collect();
            if let Some(&tid) = visible.get(idx) {
                self.select_thread(tid, cx);
            }
        }
    }

    fn on_select_slot_1(&mut self, _: &SelectSlot1, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(0, cx);
    }

    fn on_select_slot_2(&mut self, _: &SelectSlot2, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(1, cx);
    }

    fn on_select_slot_3(&mut self, _: &SelectSlot3, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(2, cx);
    }

    fn on_select_slot_4(&mut self, _: &SelectSlot4, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(3, cx);
    }

    fn on_refresh_daemon(&mut self, _: &RefreshDaemon, _window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_from_daemon(cx);
        self.toast = Some(("Synced with local Whale daemon.".into(), false));
        cx.notify();
    }

    fn on_close_window(&mut self, _: &CloseWindow, window: &mut Window, _cx: &mut Context<Self>) {
        window.remove_window();
    }

    fn start_sync_loop(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(2500))
                    .await;
                let keep_going = this.update(cx, |app, cx| {
                    if !app.sending_prompt {
                        app.refresh_from_daemon(cx);
                    }
                });
                if keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn refresh_from_daemon(&mut self, cx: &mut Context<Self>) {
        let ipc = self.ipc.clone();
        let active_tid = self.active_thread;

        cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move {
                    let status = ipc.call(&LocalIpcRequest::Status)?;
                    let threads = ipc.call(&LocalIpcRequest::ListThreads).ok();
                    let presence = ipc.call(&LocalIpcRequest::ListPresence).ok();
                    let peers = ipc.call(&LocalIpcRequest::ListPeers).ok();
                    let approvals = ipc.call(&LocalIpcRequest::ListApprovals).ok();
                    let runtime_cfg = ipc.call(&LocalIpcRequest::GetRuntimeSettings).ok();
                    let events = match active_tid {
                        Some(tid) => ipc
                            .call(&LocalIpcRequest::GetThreadEvents { thread_id: tid })
                            .ok(),
                        None => None,
                    };
                    Ok::<_, String>((
                        status,
                        threads,
                        presence,
                        peers,
                        approvals,
                        runtime_cfg,
                        events,
                    ))
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                match snapshot {
                    Ok((status, threads, presence, peers, approvals, runtime_cfg, events)) => {
                        app.daemon_online = true;
                        if let Some(LocalIpcResponse::RuntimeSettings(rt)) = runtime_cfg {
                            let should_seed_form = !app.llm_synced_once;
                            app.runtime_settings = rt;
                            if should_seed_form {
                                app.llm_synced_once = true;
                                if let Some(active) = app.active_provider().cloned() {
                                    app.load_provider_into_form_silent(&active, cx);
                                }
                            }
                        }
                        if let LocalIpcResponse::Status {
                            profile, islands, ..
                        } = status
                        {
                            app.profile = Some(profile);
                            app.islands = islands;
                        }
                        if let Some(LocalIpcResponse::Threads(list)) = threads {
                            app.initial_sync_done = true;
                            let old_titles: HashMap<ThreadId, String> = app
                                .threads
                                .iter()
                                .map(|t| (t.id, t.title.clone()))
                                .collect();
                            for item in &list {
                                if let Some(old_t) = old_titles.get(&item.id) {
                                    if old_t != &item.title && !app.title_anims.contains_key(&item.id) {
                                        app.start_title_animation(item.id, old_t, &item.title, cx);
                                    }
                                }
                            }
                            app.threads = list;
                        }
                        if let Some(LocalIpcResponse::Presence(list)) = presence {
                            app.presence = list;
                        }
                        if let Some(LocalIpcResponse::Peers(p)) = peers {
                            app.peers = p;
                        }
                        if let Some(LocalIpcResponse::Approvals(a)) = approvals {
                            app.approvals = a;
                        }
                        if let Some(LocalIpcResponse::ThreadEvents(ev)) = events {
                            if app.active_thread == active_tid {
                                app.events = ev;
                                app.warm_image_cache_for_events();
                                if app.loading_thread == active_tid {
                                    app.loading_thread = None;
                                }
                            }
                        } else if active_tid.is_none() {
                            app.loading_thread = None;
                        }
                    }
                    Err(_) => {
                        app.daemon_online = false;
                        if !app.auto_start_attempted {
                            app.auto_start_attempted = true;
                            app.start_local_daemon(cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_local_daemon(&mut self, cx: &mut Context<Self>) {
        match self.ipc.spawn_local_daemon("mac-whale") {
            Ok(child) => {
                self.managed_daemon = Some(child);
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(650))
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        app.refresh_from_daemon(cx);
                    });
                })
                .detach();
            }
            Err(err) => {
                self.toast = Some((err.into(), true));
                cx.notify();
            }
        }
    }

    fn create_new_thread(&mut self, cx: &mut Context<Self>) {
        self.settings_open = None;
        self.project_menu_open = false;
        self.thread_menu = None;
        self.composer_popover = None;
        self.active_thread = None;
        self.loading_thread = None;
        self.streaming = None;
        self.events.clear();
        self.expanded_items.clear();
        self.toast = None;
        if !self.daemon_online {
            self.start_local_daemon(cx);
        }
        cx.notify();
    }

    fn select_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if self.active_thread == Some(thread_id) && self.loading_thread.is_none() {
            self.settings_open = None;
            return;
        }
        self.settings_open = None;
        self.project_menu_open = false;
        self.thread_menu = None;
        self.composer_popover = None;
        self.active_thread = Some(thread_id);
        self.loading_thread = Some(thread_id);
        self.events.clear();
        self.expanded_items.clear();
        self.ensure_anim_loop(cx);
        cx.notify();
        self.refresh_from_daemon(cx);
    }

    fn active_project(&self) -> Option<&ProjectEntry> {
        let active_id = self.runtime_settings.active_project_id.as_deref()?;
        self.runtime_settings
            .projects
            .iter()
            .find(|p| p.id == active_id)
    }

    fn project_label_for_worktree(&self, worktree: Option<&str>) -> Option<String> {
        let wt = worktree.map(str::trim).filter(|s| !s.is_empty())?;
        if let Some(proj) = self.runtime_settings.projects.iter().find(|p| p.path == wt) {
            return Some(proj.name.clone());
        }
        std::path::Path::new(wt)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| Some(wt.to_string()))
    }

    fn active_session_project_label(&self) -> Option<String> {
        if let Some(tid) = self.active_thread {
            if let Some(t) = self.threads.iter().find(|t| t.id == tid) {
                return self.project_label_for_worktree(t.worktree.as_deref());
            }
        }
        self.active_project().map(|p| p.name.clone())
    }

    fn toggle_project_collapsed(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.collapsed_projects.remove(&key) {
            self.collapsed_projects.insert(key);
        }
        cx.notify();
    }

    fn thread_count_for_scope(&self, project_path: Option<&str>) -> usize {
        self.threads
            .iter()
            .filter(|t| !t.archived)
            .filter(|t| match project_path {
                Some(path) => t.worktree.as_deref() == Some(path),
                None => t.worktree.as_deref().map(str::trim).unwrap_or("").is_empty(),
            })
            .count()
    }

    fn toggle_project_menu(&mut self, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.composer_popover = None;
        self.project_menu_open = !self.project_menu_open;
        if self.project_menu_open {
            self.project_menu_opened_at = Some(Instant::now());
            self.ensure_anim_loop(cx);
        } else {
            self.project_menu_opened_at = None;
        }
        cx.notify();
    }

    fn select_project(&mut self, project_id: Option<String>, cx: &mut Context<Self>) {
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        // Start a fresh new session when switching project / No Project scope.
        self.active_thread = None;
        self.loading_thread = None;
        self.events.clear();
        self.expanded_items.clear();

        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::SelectProject { project_id }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_runtime_ipc_result(res, None, false, cx);
            });
        })
        .detach();
    }

    fn open_add_project_picker(&mut self, cx: &mut Context<Self>) {
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        cx.notify();

        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select Project Folder".into()),
        });
        let ipc = self.ipc.clone();

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(chosen) = paths.into_iter().next() else {
                return;
            };
            let path_str = chosen.to_string_lossy().into_owned();
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::AddProject {
                        path: path_str,
                        name: None,
                        make_active: true,
                    })
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                app.active_thread = None;
                app.loading_thread = None;
                app.events.clear();
                app.apply_runtime_ipc_result(res, Some("Added project.".into()), false, cx);
            });
        })
        .detach();
    }

    fn remove_project(&mut self, id: String, cx: &mut Context<Self>) {
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::RemoveProject { id }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_runtime_ipc_result(res, Some("Removed project.".into()), false, cx);
            });
        })
        .detach();
    }

    fn alloc_image_id(&mut self) -> u64 {
        let id = self.next_image_id;
        self.next_image_id = self.next_image_id.wrapping_add(1).max(1);
        id
    }

    fn warm_image_cache_for_events(&mut self) {
        for ev in &self.events {
            if let ThreadEvent::UserMessage { images, .. } = ev {
                for att in images {
                    let key = attachment_cache_key(att);
                    if !self.image_preview_cache.contains_key(&key) {
                        if let Some(decoded) = decode_attachment_preview(att) {
                            self.image_preview_cache.insert(key, decoded);
                        }
                    }
                }
            }
        }
    }

    fn handle_pasted_images(
        &mut self,
        images: Vec<Image>,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let mut added = 0usize;
        let mut last_err: Option<String> = None;

        for img_data in images {
            if self.pending_images.len() >= MAX_PENDING_IMAGES {
                last_err = Some(format!("Maximum {MAX_PENDING_IMAGES} images per message."));
                break;
            }
            let id = self.alloc_image_id();
            match pending_from_gpui_image(img_data, id, self.pending_images.len()) {
                Ok(pending) => {
                    self.pending_images.push(pending);
                    added += 1;
                }
                Err(e) => last_err = Some(e),
            }
        }

        for path in paths {
            if self.pending_images.len() >= MAX_PENDING_IMAGES {
                last_err = Some(format!("Maximum {MAX_PENDING_IMAGES} images per message."));
                break;
            }
            let id = self.alloc_image_id();
            match load_image_from_path(&path, id) {
                Ok(pending) => {
                    self.pending_images.push(pending);
                    added += 1;
                }
                Err(e) => last_err = Some(e),
            }
        }

        if let Some(err) = last_err {
            self.show_toast(err, true, cx);
        } else if added > 0 {
            cx.notify();
        }
    }

    fn attach_image_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.handle_pasted_images(Vec::new(), paths, cx);
    }

    fn open_image_picker(&mut self, cx: &mut Context<Self>) {
        self.composer_popover = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach Images".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.attach_image_paths(paths, cx);
            });
        })
        .detach();
    }

    fn remove_pending_image(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending_images.retain(|img| img.id != id);
        cx.notify();
    }

    fn ensure_project_files_and_skills_loaded(&mut self, cx: &mut Context<Self>) {
        let proj_root = self.effective_project_dir();
        if self.project_files_root == proj_root && (!self.project_files_cache.is_empty() || proj_root.is_none()) {
            return;
        }
        self.project_files_root = proj_root.clone();
        self.skills_cache = discover_skills(proj_root.as_deref());
        let Some(root) = proj_root else {
            self.project_files_cache.clear();
            return;
        };
        let target_root = root.clone();
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { collect_project_files(&root) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.project_files_root.as_ref() == Some(&target_root) {
                    app.project_files_cache = files;
                    let text = app.prompt_input.read(cx).text();
                    app.recompute_composer_candidates(&text);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn recompute_composer_candidates(&mut self, text: &str) {
        let Some(trigger) = parse_active_trigger(text) else {
            self.composer_trigger = None;
            self.composer_candidates.clear();
            self.composer_selected_idx = 0;
            return;
        };
        let candidates = build_candidates(&trigger, &self.project_files_cache, &self.skills_cache);
        if self.composer_selected_idx >= candidates.len() {
            self.composer_selected_idx = 0;
        }
        self.composer_trigger = Some(trigger);
        self.composer_candidates = candidates;
    }

    fn update_composer_autocomplete(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(trigger) = parse_active_trigger(text) {
            if matches!(trigger.kind, TriggerKind::File | TriggerKind::Skill) {
                self.ensure_project_files_and_skills_loaded(cx);
            }
            self.recompute_composer_candidates(text);
        } else {
            self.composer_trigger = None;
            self.composer_candidates.clear();
            self.composer_selected_idx = 0;
        }
        cx.notify();
    }

    fn handle_composer_nav(
        &mut self,
        key: InputNavKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_trigger.is_none() || self.composer_candidates.is_empty() {
            return;
        }
        let len = self.composer_candidates.len();
        match key {
            InputNavKey::Up => {
                self.composer_selected_idx = if self.composer_selected_idx == 0 {
                    len - 1
                } else {
                    self.composer_selected_idx - 1
                };
                cx.notify();
            }
            InputNavKey::Down => {
                self.composer_selected_idx = (self.composer_selected_idx + 1) % len;
                cx.notify();
            }
            InputNavKey::Tab => {
                let idx = self.composer_selected_idx;
                self.accept_composer_candidate(idx, window, cx);
            }
        }
    }

    fn accept_composer_candidate(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self.composer_trigger.clone() else {
            return;
        };
        let Some(candidate) = self.composer_candidates.get(idx).cloned() else {
            return;
        };

        self.composer_trigger = None;
        self.composer_candidates.clear();
        self.composer_selected_idx = 0;

        if let Some(cmd) = candidate.slash_cmd {
            self.prompt_input
                .update(cx, |input, cx| input.clear(window, cx));
            self.execute_slash_command(cmd, window, cx);
            return;
        }

        let current_text = self.prompt_input.read(cx).text();
        let next_text = apply_completion(&current_text, trigger.token_start, &candidate.insert_text);
        self.prompt_input
            .update(cx, |input, cx| input.set_text(next_text, window, cx));
        self.focus_prompt(window, cx);
        cx.notify();
    }

    fn execute_slash_command(
        &mut self,
        cmd: SlashCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd {
            SlashCommand::New | SlashCommand::Clear => {
                self.create_new_thread(cx);
                self.focus_prompt(window, cx);
            }
            SlashCommand::Model => {
                self.toggle_composer_popover(ComposerPopover::ProviderModel, cx);
            }
            SlashCommand::Effort => {
                self.toggle_composer_popover(ComposerPopover::Effort, cx);
            }
            SlashCommand::Sandbox => {
                self.toggle_composer_popover(ComposerPopover::Sandbox, cx);
            }
            SlashCommand::Terminal => {
                self.toggle_terminal(window, cx);
            }
            SlashCommand::Changes => {
                if !self.side_panel_open {
                    self.side_panel_tab = SidePanelTab::Changes;
                    self.toggle_side_panel(cx);
                } else if self.side_panel_tab != SidePanelTab::Changes {
                    self.side_panel_tab = SidePanelTab::Changes;
                    self.refresh_git_changes(cx);
                } else {
                    self.toggle_side_panel(cx);
                }
            }
            SlashCommand::Settings => {
                self.set_settings_open(Some(SettingsTab::General), cx);
            }
            SlashCommand::Title => {
                if let Some(tid) = self.active_thread {
                    self.generate_thread_title(tid, cx);
                } else {
                    self.show_toast("Start a session first before generating a title.", false, cx);
                }
            }
            SlashCommand::Compact => {
                self.send_prompt_text(
                    "Summarize our conversation so far into a concise technical brief covering decisions made, files changed, and open next steps.".into(),
                    window,
                    cx,
                );
            }
        }
    }

    fn handle_prompt_submit(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_trigger.is_some() && !self.composer_candidates.is_empty() {
            let idx = self.composer_selected_idx;
            self.accept_composer_candidate(idx, window, cx);
            return;
        }
        if let Some(cmd) = SlashCommand::parse_exact(&text) {
            self.prompt_input
                .update(cx, |input, cx| input.clear(window, cx));
            self.execute_slash_command(cmd, window, cx);
            return;
        }
        self.send_prompt_text(text, window, cx);
    }

    fn cancel_active_turn(&mut self, cx: &mut Context<Self>) {
        if let Some(flag) = self.active_stream_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        if self.sending_prompt || self.streaming.is_some() {
            self.sending_prompt = false;
            self.streaming = None;
            self.generating_title = None;
            self.show_toast("Stopped current generation.", false, cx);
        }
    }

    fn send_prompt_text(&mut self, prompt: String, window: &mut Window, cx: &mut Context<Self>) {
        if (prompt.trim().is_empty() && self.pending_images.is_empty()) || self.sending_prompt {
            return;
        }
        self.composer_trigger = None;
        self.composer_candidates.clear();
        self.composer_selected_idx = 0;
        let proj_root = self.effective_project_dir();
        if self.project_files_root != proj_root {
            self.skills_cache = discover_skills(proj_root.as_deref());
        }
        let prompt = expand_skills_in_prompt(&prompt, &self.skills_cache);
        if !self.daemon_online {
            self.toast = Some((
                "Local daemon is still starting. Retry in a moment.".into(),
                true,
            ));
            cx.notify();
            return;
        }

        self.prompt_input
            .update(cx, |input, cx| input.clear(window, cx));
        let drained = std::mem::take(&mut self.pending_images);
        let mut attachments = Vec::with_capacity(drained.len());
        for item in drained {
            let key = attachment_cache_key(&item.attachment);
            self.image_preview_cache.insert(key, item.preview);
            attachments.push(item.attachment);
        }

        self.sending_prompt = true;
        self.toast = None;

        // Optimistically display the user's message + attached images immediately and scroll to bottom.
        let optimistic_tid = self.active_thread.unwrap_or_default();
        let author = self
            .profile
            .as_ref()
            .map(|p| p.whale_id.clone())
            .unwrap_or_else(|| WhaleId("local".into()));
        self.events.push(ThreadEvent::UserMessage {
            thread_id: optimistic_tid,
            turn_id: TurnId::new(),
            author,
            content: prompt.clone(),
            images: attachments.clone(),
            timestamp: Utc::now(),
        });

        let (stream_tx, stream_rx) = mpsc::channel::<TurnStreamChunk>();
        self.streaming = Some(ActiveStreamState {
            thread_id: optimistic_tid,
            started_at: Instant::now(),
            reasoning_full: String::new(),
            reasoning_shown_chars: 0,
            content_full: String::new(),
            content_shown_chars: 0,
            live_tools: Vec::new(),
            reasoning_expanded: self.expand_reasoning_by_default,
            rx: stream_rx,
        });
        self.scroll_handle.scroll_to_bottom();
        self.ensure_anim_loop(cx);
        cx.notify();

        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.active_stream_cancel = Some(cancel_flag.clone());
        let ipc = self.ipc.clone();
        let existing_tid = self.active_thread;
        let active_project_path = self.active_project().map(|p| p.path.clone());
        let initial_title = if !prompt.trim().is_empty() {
            prompt.chars().take(42).collect()
        } else if let Some(name) = attachments.first().and_then(|a| a.filename.clone()) {
            format!("Image: {name}")
        } else {
            "Image Session".into()
        };

        cx.spawn(async move |this, cx| {
            let cancel_for_bg = cancel_flag.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let (tid, created_summary) = match existing_tid {
                        Some(id) => (id, None),
                        None => match ipc.call(&LocalIpcRequest::CreateThread {
                            title: initial_title,
                            worktree: active_project_path,
                            shared_in_ocean: false,
                        })? {
                            LocalIpcResponse::ThreadCreated(s) => (s.id, Some(s)),
                            other => return Err(format!("Failed to create thread: {other:?}")),
                        },
                    };
                    let turn = ipc.call_streaming(
                        &LocalIpcRequest::SendPromptStream {
                            thread_id: tid,
                            prompt,
                            images: attachments,
                        },
                        cancel_for_bg,
                        |frame| {
                            if let LocalIpcResponse::StreamChunk { chunk, .. } = frame {
                                let _ = stream_tx.send(chunk);
                            }
                        },
                    )?;
                    let events = ipc.call(&LocalIpcRequest::GetThreadEvents { thread_id: tid })?;
                    Ok::<_, String>((tid, created_summary, turn, events))
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                // Drain any final queued chunks (including auto-generated TitleUpdated) before clearing.
                let mut final_title: Option<ThreadSummary> = None;
                if let Some(stream) = &mut app.streaming {
                    let (_, t_upd, _) = stream.drain_and_advance();
                    final_title = t_upd;
                }
                let was_cancelled = cancel_flag.load(Ordering::Relaxed);
                if app
                    .active_stream_cancel
                    .as_ref()
                    .is_some_and(|f| Arc::ptr_eq(f, &cancel_flag))
                {
                    app.active_stream_cancel = None;
                }
                app.sending_prompt = false;
                app.streaming = None;
                app.generating_title = None;
                match outcome {
                    Ok((tid, created_summary, turn, events)) => {
                        app.active_thread = Some(tid);
                        if let Some(summary) = created_summary {
                            app.replace_thread_summary(summary);
                        }
                        if let Some(updated_title) = final_title {
                            app.replace_thread_summary_animated(updated_title, cx);
                        }
                        if let LocalIpcResponse::ThreadEvents(ev) = events {
                            app.events = ev;
                            app.warm_image_cache_for_events();
                            app.scroll_handle.scroll_to_bottom();
                        }
                        if let StreamCallOutcome::Completed(LocalIpcResponse::Error(err)) = turn {
                            app.show_toast(err.message, true, cx);
                        }
                        if app.side_panel_open && app.side_panel_tab == SidePanelTab::Changes {
                            app.refresh_git_changes(cx);
                        }
                        app.refresh_from_daemon(cx);
                    }
                    Err(err) => {
                        if !was_cancelled {
                            app.show_toast(err, true, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn active_provider(&self) -> Option<&ProviderProfile> {
        self.runtime_settings
            .providers
            .iter()
            .find(|p| p.id == self.runtime_settings.active_provider_id)
            .or_else(|| self.runtime_settings.providers.first())
    }

    fn load_provider_into_form_silent(&mut self, p: &ProviderProfile, cx: &mut Context<Self>) {
        self.editing_provider_id = Some(p.id.clone());
        self.editing_provider_protocol = p.protocol;
        self.editing_provider_preset_id = p.preset_id.clone();
        self.discovered_models.clear();
        self.provider_name_input
            .update(cx, |i, cx| i.set_text_silent(p.name.clone(), cx));
        self.base_url_input
            .update(cx, |i, cx| i.set_text_silent(p.base_url.clone(), cx));
        self.model_input
            .update(cx, |i, cx| i.set_text_silent(p.models.join(", "), cx));
        let key_placeholder = if p.has_api_key {
            "Key saved locally (leave blank to keep current key)".to_string()
        } else {
            p.preset_id
                .as_deref()
                .and_then(find_provider_preset)
                .map(|pr| pr.api_key_placeholder)
                .unwrap_or_else(|| "sk-... (optional for local endpoints)".into())
        };
        self.api_key_input.update(cx, |i, cx| {
            i.set_text_silent(String::new(), cx);
            i.set_placeholder(key_placeholder, cx);
        });
    }

    fn load_provider_into_form(
        &mut self,
        p: &ProviderProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_provider_id = Some(p.id.clone());
        self.editing_provider_protocol = p.protocol;
        self.editing_provider_preset_id = p.preset_id.clone();
        self.discovered_models.clear();
        self.provider_name_input
            .update(cx, |i, cx| i.set_text(p.name.clone(), window, cx));
        self.base_url_input
            .update(cx, |i, cx| i.set_text(p.base_url.clone(), window, cx));
        self.model_input
            .update(cx, |i, cx| i.set_text(p.models.join(", "), window, cx));
        let key_placeholder = if p.has_api_key {
            "Key saved locally (leave blank to keep current key)".to_string()
        } else {
            p.preset_id
                .as_deref()
                .and_then(find_provider_preset)
                .map(|pr| pr.api_key_placeholder)
                .unwrap_or_else(|| "sk-... (optional for local endpoints)".into())
        };
        self.api_key_input.update(cx, |i, cx| {
            i.clear(window, cx);
            i.set_placeholder(key_placeholder, cx);
        });
        cx.notify();
    }

    fn select_provider_preset(
        &mut self,
        preset: &ProviderPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing) = self
            .runtime_settings
            .providers
            .iter()
            .find(|p| p.preset_id.as_deref() == Some(preset.id.as_str()) || p.id == preset.id)
            .cloned()
        {
            self.load_provider_into_form(&existing, window, cx);
            window.focus(&self.api_key_input.focus_handle(cx), cx);
            return;
        }

        self.editing_provider_id = None;
        self.editing_provider_protocol = preset.protocol;
        self.editing_provider_preset_id = Some(preset.id.clone());
        self.discovered_models.clear();
        self.provider_name_input
            .update(cx, |i, cx| i.set_text(preset.name.clone(), window, cx));
        self.base_url_input
            .update(cx, |i, cx| i.set_text(preset.base_url.clone(), window, cx));
        self.model_input.update(cx, |i, cx| {
            i.set_text(preset.default_models.join(", "), window, cx)
        });
        self.api_key_input.update(cx, |i, cx| {
            i.clear(window, cx);
            i.set_placeholder(preset.api_key_placeholder.clone(), cx);
        });
        if preset.requires_api_key {
            window.focus(&self.api_key_input.focus_handle(cx), cx);
        } else {
            window.focus(&self.base_url_input.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn start_custom_provider_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_provider_id = None;
        self.editing_provider_protocol = ProviderProtocol::OpenAiCompatible;
        self.editing_provider_preset_id = None;
        self.discovered_models.clear();
        self.provider_name_input.update(cx, |i, cx| {
            i.clear(window, cx);
            i.set_placeholder("e.g. Company Gateway, Local SGLang, My Proxy", cx);
        });
        self.base_url_input.update(cx, |i, cx| {
            i.clear(window, cx);
            i.set_placeholder("https://api.example.com/v1", cx);
        });
        self.model_input.update(cx, |i, cx| {
            i.clear(window, cx);
            i.set_placeholder("model-1, model-2 (or click Fetch Models)", cx);
        });
        self.api_key_input.update(cx, |i, cx| {
            i.clear(window, cx);
            i.set_placeholder("sk-... (optional for local endpoints)", cx);
        });
        window.focus(&self.provider_name_input.focus_handle(cx), cx);
        cx.notify();
    }

    fn set_editing_provider_protocol(
        &mut self,
        protocol: ProviderProtocol,
        cx: &mut Context<Self>,
    ) {
        self.editing_provider_protocol = protocol;
        let url_placeholder = match protocol {
            ProviderProtocol::OpenAiCompatible => "https://api.example.com/v1",
            ProviderProtocol::Anthropic => "https://api.anthropic.com/v1",
        };
        self.base_url_input
            .update(cx, |i, cx| i.set_placeholder(url_placeholder, cx));
        cx.notify();
    }

    fn fetch_provider_models_for_form(&mut self, cx: &mut Context<Self>) {
        if self.fetching_provider_models {
            return;
        }
        let base_url = self.base_url_input.read(cx).text().trim().to_string();
        if base_url.is_empty() {
            self.show_toast("Enter a Base URL before fetching models.", true, cx);
            return;
        }
        let api_key_raw = self.api_key_input.read(cx).text().trim().to_string();
        let api_key = if api_key_raw.is_empty() {
            None
        } else {
            Some(api_key_raw)
        };
        let provider_id = self.editing_provider_id.clone();
        let protocol = self.editing_provider_protocol;
        let ipc = self.ipc.clone();

        self.fetching_provider_models = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::FetchProviderModels {
                        provider_id,
                        protocol,
                        base_url,
                        api_key,
                    })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.fetching_provider_models = false;
                match res {
                    Ok(LocalIpcResponse::ProviderModels(models)) => {
                        let count = models.len();
                        if models.is_empty() {
                            app.show_toast(
                                "Connected, but endpoint returned no models.",
                                false,
                                cx,
                            );
                        } else {
                            let existing = app.model_input.read(cx).text().trim().to_string();
                            if existing.is_empty() || existing == "local-model" {
                                let initial: Vec<String> =
                                    models.iter().take(6).cloned().collect();
                                app.model_input.update(cx, |i, cx| {
                                    i.set_text_silent(initial.join(", "), cx);
                                });
                            }
                            app.discovered_models = models;
                            app.show_toast(
                                format!(
                                    "Discovered {count} model{}. Click chips below to add or remove.",
                                    if count == 1 { "" } else { "s" }
                                ),
                                false,
                                cx,
                            );
                        }
                    }
                    Ok(LocalIpcResponse::Error(e)) => {
                        app.show_toast(format!("Model discovery failed: {}", e.message), true, cx);
                    }
                    Err(e) => {
                        app.show_toast(format!("Model discovery failed: {e}"), true, cx);
                    }
                    _ => {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn toggle_discovered_model_in_form(
        &mut self,
        model: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current: Vec<String> = self
            .model_input
            .read(cx)
            .text()
            .split([',', '\n'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(pos) = current.iter().position(|m| m == &model) {
            current.remove(pos);
        } else {
            current.push(model);
        }
        self.model_input
            .update(cx, |i, cx| i.set_text(current.join(", "), window, cx));
        cx.notify();
    }

    fn toggle_composer_popover(&mut self, target: ComposerPopover, cx: &mut Context<Self>) {
        self.thread_menu = None;
        if self.composer_popover == Some(target) {
            self.composer_popover = None;
            self.popover_opened_at = None;
        } else {
            self.composer_popover = Some(target);
            self.popover_opened_at = Some(Instant::now());
            self.ensure_anim_loop(cx);
        }
        cx.notify();
    }

    fn apply_runtime_ipc_result(
        &mut self,
        res: Result<LocalIpcResponse, String>,
        toast_msg: Option<String>,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        if close_popover {
            self.composer_popover = None;
        }
        match res {
            Ok(LocalIpcResponse::RuntimeSettings(snap)) => {
                self.runtime_settings = snap;
                if let Some(msg) = toast_msg {
                    self.show_toast(msg, false, cx);
                } else {
                    cx.notify();
                }
            }
            Ok(LocalIpcResponse::Error(e)) => {
                self.show_toast(e.message, true, cx);
            }
            Err(e) => {
                self.show_toast(e, true, cx);
            }
            _ => {}
        }
    }

    fn select_provider(
        &mut self,
        provider_id: String,
        model: Option<String>,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::SelectProvider { provider_id, model })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_runtime_ipc_result(res, None, close_popover, cx);
            });
        })
        .detach();
    }

    fn select_model(&mut self, model: String, close_popover: bool, cx: &mut Context<Self>) {
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::SelectModel { model }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_runtime_ipc_result(res, None, close_popover, cx);
            });
        })
        .detach();
    }

    fn set_reasoning_effort(
        &mut self,
        effort: ReasoningEffort,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::SetReasoningEffort { effort }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_runtime_ipc_result(res, None, close_popover, cx);
            });
        })
        .detach();
    }

    fn set_sandbox_mode(
        &mut self,
        mode: SandboxMode,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        let ipc = self.ipc.clone();
        let notice = if mode == SandboxMode::FullAccess {
            Some("Sandbox set to Full Access — unrestricted host files & commands enabled.".into())
        } else {
            None
        };
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::SetSandboxMode { mode }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_runtime_ipc_result(res, notice, close_popover, cx);
            });
        })
        .detach();
    }

    fn save_provider_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.provider_name_input.read(cx).text().trim().to_string();
        let base_url = self.base_url_input.read(cx).text().trim().to_string();
        let api_key_raw = self.api_key_input.read(cx).text().trim().to_string();
        let models_raw = self.model_input.read(cx).text();
        let models: Vec<String> = models_raw
            .split([',', '\n'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if name.is_empty() || base_url.is_empty() || models.is_empty() {
            self.toast = Some((
                "Provider name, Base URL, and at least one model are required.".into(),
                true,
            ));
            cx.notify();
            return;
        }

        let id = self.editing_provider_id.clone().unwrap_or_default();
        let protocol = self.editing_provider_protocol;
        let preset_id = self.editing_provider_preset_id.clone();
        let api_key = if api_key_raw.is_empty() {
            None
        } else {
            Some(api_key_raw)
        };
        self.api_key_input.update(cx, |i, cx| i.clear(window, cx));

        let ipc = self.ipc.clone();
        let toast_name = name.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::UpsertProvider {
                        id,
                        name,
                        protocol,
                        base_url,
                        api_key,
                        models,
                        preset_id,
                        make_active: true,
                    })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                let ok = matches!(res, Ok(LocalIpcResponse::RuntimeSettings(_)));
                app.apply_runtime_ipc_result(
                    res,
                    Some(format!("Saved provider \"{toast_name}\" and set active.")),
                    false,
                    cx,
                );
                if ok {
                    app.discovered_models.clear();
                    if let Some(active) = app.active_provider().cloned() {
                        app.load_provider_into_form_silent(&active, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn delete_provider(&mut self, id: String, cx: &mut Context<Self>) {
        let ipc = self.ipc.clone();
        let deleted_id = id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::DeleteProvider { id }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_runtime_ipc_result(res, Some("Removed provider.".into()), false, cx);
                if app.editing_provider_id.as_deref() == Some(deleted_id.as_str()) {
                    if let Some(active) = app.active_provider().cloned() {
                        app.load_provider_into_form_silent(&active, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn grant_peer_role(&mut self, role: RolePreset, window: &mut Window, cx: &mut Context<Self>) {
        let peer_hex = self.peer_input.read(cx).text().trim().to_string();
        if peer_hex.is_empty() {
            self.toast = Some(("Paste a peer WhaleId first.".into(), true));
            cx.notify();
            return;
        }
        self.peer_input
            .update(cx, |input, cx| input.clear(window, cx));
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::GrantPeer {
                        peer: WhaleId(peer_hex),
                        role,
                        allowed_repos: vec![],
                        require_host_approval: true,
                    })
                })
                .await;
            let _ = this.update(cx, |app, cx| match res {
                Ok(LocalIpcResponse::Ok) => {
                    app.toast = Some((format!("Granted {role:?} access.").into(), false));
                    app.refresh_from_daemon(cx);
                }
                Ok(LocalIpcResponse::Error(e)) => {
                    app.toast = Some((e.message.into(), true));
                    cx.notify();
                }
                Err(e) => {
                    app.toast = Some((e.into(), true));
                    cx.notify();
                }
                _ => {}
            });
        })
        .detach();
    }

    fn revoke_peer(&mut self, peer: WhaleId, cx: &mut Context<Self>) {
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let _ = cx
                .background_executor()
                .spawn(async move {
                    let _ = ipc.call(&LocalIpcRequest::RevokePeer { peer });
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.toast = Some(("Revoked peer capability grant.".into(), false));
                app.refresh_from_daemon(cx);
            });
        })
        .detach();
    }

    fn decide_approval(
        &mut self,
        approval_id: uuid::Uuid,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let _ = cx
                .background_executor()
                .spawn(async move {
                    let _ = ipc.call(&LocalIpcRequest::DecideApproval {
                        approval_id,
                        decision,
                    });
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.refresh_from_daemon(cx);
            });
        })
        .detach();
    }

    fn is_item_expanded(&self, idx: usize) -> bool {
        if self.expand_reasoning_by_default {
            !self.expanded_items.contains(&idx)
        } else {
            self.expanded_items.contains(&idx)
        }
    }

    fn toggle_item_expanded(&mut self, idx: usize, cx: &mut Context<Self>) {
        if !self.expanded_items.remove(&idx) {
            self.expanded_items.insert(idx);
        }
        cx.notify();
    }

    fn open_thread_menu(
        &mut self,
        thread_id: ThreadId,
        anchor: MenuAnchor,
        anchor_y_px: f32,
        cx: &mut Context<Self>,
    ) {
        self.composer_popover = None;
        if self.thread_menu == Some((thread_id, anchor)) {
            self.thread_menu = None;
            self.menu_opened_at = None;
        } else {
            self.thread_menu = Some((thread_id, anchor));
            self.thread_menu_y = anchor_y_px.clamp(48.0, 520.0);
            self.menu_opened_at = Some(Instant::now());
            self.ensure_anim_loop(cx);
        }
        cx.notify();
    }

    fn begin_rename(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let current_title = self
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.title.clone())
            .unwrap_or_default();
        self.thread_menu = None;
        self.active_thread = Some(thread_id);
        self.renaming_thread = Some(thread_id);
        self.rename_input
            .update(cx, |input, cx| input.set_text(current_title, window, cx));
        window.focus(&self.rename_input.focus_handle(cx), cx);
        cx.notify();
    }

    fn commit_rename(&mut self, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tid) = self.renaming_thread.take() else {
            return;
        };
        self.focus_prompt(window, cx);
        let cleaned = title.trim().to_string();
        if cleaned.is_empty() {
            cx.notify();
            return;
        }
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::RenameThread {
                        thread_id: tid,
                        title: cleaned,
                    })
                })
                .await;
            let _ = this.update(cx, |app, cx| match res {
                Ok(LocalIpcResponse::ThreadUpdated(updated)) => {
                    app.replace_thread_summary_animated(updated, cx);
                    cx.notify();
                }
                Ok(LocalIpcResponse::Error(e)) => {
                    app.show_toast(e.message, true, cx);
                }
                Err(e) => {
                    app.show_toast(e, true, cx);
                }
                _ => {}
            });
        })
        .detach();
    }

    fn generate_thread_title(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.generating_title = Some(thread_id);
        self.ensure_anim_loop(cx);
        cx.notify();

        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::GenerateThreadTitle { thread_id })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.generating_title = None;
                match res {
                    Ok(LocalIpcResponse::ThreadUpdated(updated)) => {
                        app.replace_thread_summary_animated(updated, cx);
                    }
                    Ok(LocalIpcResponse::Error(e)) => {
                        app.show_toast(e.message, true, cx);
                    }
                    Err(e) => {
                        app.show_toast(e, true, cx);
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_pin_thread(&mut self, thread_id: ThreadId, pinned: bool, cx: &mut Context<Self>) {
        self.thread_menu = None;
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::SetThreadPinned { thread_id, pinned })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(LocalIpcResponse::ThreadUpdated(_)) = res {
                    app.refresh_from_daemon(cx);
                }
            });
        })
        .detach();
    }

    fn toggle_archive_thread(
        &mut self,
        thread_id: ThreadId,
        archived: bool,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu = None;
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::SetThreadArchived {
                        thread_id,
                        archived,
                    })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(LocalIpcResponse::ThreadUpdated(_)) = res {
                    if archived && app.active_thread == Some(thread_id) {
                        app.active_thread = app
                            .threads
                            .iter()
                            .find(|t| t.id != thread_id && !t.archived)
                            .map(|t| t.id);
                        app.events.clear();
                    }
                    app.toast = Some((
                        if archived {
                            "Thread archived."
                        } else {
                            "Thread restored from archive."
                        }
                        .into(),
                        false,
                    ));
                    app.refresh_from_daemon(cx);
                }
            });
        })
        .detach();
    }

    fn toggle_share_thread(&mut self, thread_id: ThreadId, shared: bool, cx: &mut Context<Self>) {
        self.thread_menu = None;
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::SetThreadShared {
                        thread_id,
                        shared_in_ocean: shared,
                    })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(LocalIpcResponse::ThreadUpdated(updated)) = res {
                    app.replace_thread_summary(updated);
                    app.toast = Some((
                        if shared {
                            "Thread shared in Ocean."
                        } else {
                            "Thread set to local only."
                        }
                        .into(),
                        false,
                    ));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn duplicate_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_menu = None;
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::DuplicateThread { thread_id }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(LocalIpcResponse::ThreadCreated(dup)) = res {
                    app.active_thread = Some(dup.id);
                    app.threads.insert(0, dup);
                    app.toast = Some(("Duplicated thread.".into(), false));
                    app.refresh_from_daemon(cx);
                }
            });
        })
        .detach();
    }

    fn delete_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_menu = None;
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&LocalIpcRequest::DeleteThread { thread_id }) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(LocalIpcResponse::Ok) = res {
                    app.threads.retain(|t| t.id != thread_id);
                    if app.active_thread == Some(thread_id) {
                        app.active_thread = app
                            .threads
                            .iter()
                            .find(|t| !t.archived)
                            .map(|t| t.id);
                        app.events.clear();
                    }
                    app.toast = Some(("Deleted thread.".into(), false));
                    app.refresh_from_daemon(cx);
                }
            });
        })
        .detach();
    }

    fn replace_thread_summary(&mut self, updated: ThreadSummary) {
        if let Some(existing) = self.threads.iter_mut().find(|t| t.id == updated.id) {
            *existing = updated;
        } else {
            self.threads.insert(0, updated);
        }
    }

    fn replace_thread_summary_animated(&mut self, updated: ThreadSummary, cx: &mut Context<Self>) {
        let prev_title = self
            .threads
            .iter()
            .find(|t| t.id == updated.id)
            .map(|t| t.title.clone());
        let tid = updated.id;
        let new_title = updated.title.clone();
        self.replace_thread_summary(updated);
        if let Some(old_title) = prev_title {
            self.start_title_animation(tid, &old_title, &new_title, cx);
        }
    }

    fn render_thread_row(
        &self,
        t: &ThreadSummary,
        show_project_tag: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = self.active_thread == Some(t.id);
        let menu_open_here = self
            .thread_menu
            .is_some_and(|(id, anchor)| id == t.id && anchor == MenuAnchor::Sidebar);
        let is_hovered = self.hovered_thread == Some(t.id);
        let show_more_btn = is_hovered || menu_open_here;
        let is_generating = self.generating_title == Some(t.id);
        let tid = t.id;
        let (title_display, show_caret, is_typing) = self.rendered_title(tid, &t.title);
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let active_ago = format_relative_active_time(t.updated_at, Utc::now());
        let proj_tag = if show_project_tag {
            self.project_label_for_worktree(t.worktree.as_deref())
        } else {
            None
        };

        div()
            .id(SharedString::from(format!("nav-thread-{}", tid.0)))
            .w_full()
            .min_w_0()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .bg(if is_active || menu_open_here {
                rgb(0x1b1e28)
            } else {
                rgba(0x00000000)
            })
            .hover(|s| s.bg(rgb(0x161922)))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    if this.hovered_thread != Some(tid) {
                        this.hovered_thread = Some(tid);
                        cx.notify();
                    }
                } else if this.hovered_thread == Some(tid) {
                    this.hovered_thread = None;
                    cx.notify();
                }
            }))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1p5()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.select_thread(tid, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .when(is_generating, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .opacity(pulse)
                                .child(icon(Icon::Sparkles, 11.5, 0x38bdf8)),
                        )
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(if is_active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if show_caret && is_typing {
                                rgb(0xe0f2fe)
                            } else if is_active {
                                rgb(0xf3f4f6)
                            } else {
                                rgb(0x9ca3af)
                            })
                            .child(title_display),
                    )
                    .when(show_caret, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .w(px(1.5))
                                .h(px(12.0))
                                .rounded_full()
                                .bg(rgb(0x38bdf8)),
                        )
                    }),
            )
            .when_some(proj_tag, |el, tag| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(64.0))
                        .truncate()
                        .text_size(px(10.0))
                        .text_color(rgb(0x525866))
                        .child(tag),
                )
            })
            .when(t.shared_in_ocean, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .size(px(5.5))
                        .rounded_full()
                        .bg(rgb(0x38bdf8)),
                )
            })
            .child(if show_more_btn {
                div()
                    .id(SharedString::from(format!("thread-more-{}", tid.0)))
                    .flex_shrink_0()
                    .size(px(22.0))
                    .rounded_sm()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if menu_open_here {
                        rgb(0x282d3d)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(|s| s.bg(rgb(0x252a38)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            let y: f32 = ev.position.y.into();
                            this.open_thread_menu(tid, MenuAnchor::Sidebar, y - 12.0, cx);
                        }),
                    )
                    .child(icon(
                        Icon::MoreHorizontal,
                        13.0,
                        if menu_open_here || is_active {
                            0xd1d5db
                        } else {
                            0x8b92a5
                        },
                    ))
                    .into_any_element()
            } else {
                div()
                    .flex_shrink_0()
                    .min_w(px(22.0))
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_size(px(11.0))
                    .text_color(if is_active {
                        rgb(0x8b92a5)
                    } else {
                        rgb(0x6b7280)
                    })
                    .child(active_ago)
                    .into_any_element()
            })
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_settings = self.settings_open.is_some();
        let pending_approvals = self
            .approvals
            .iter()
            .filter(|(_, d)| *d == ApprovalDecision::Pending)
            .count();

        let search_q = self.sidebar_search_query.trim().to_ascii_lowercase();
        let searching = !search_q.is_empty();
        let matches_search = |t: &&ThreadSummary| -> bool {
            thread_matches_search_query(t, &self.runtime_settings.projects, &search_q)
        };

        let pinned_threads: Vec<&ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| !t.archived && t.pinned)
            .filter(matches_search)
            .collect();
        let regular_threads: Vec<&ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| !t.archived && !t.pinned)
            .filter(matches_search)
            .collect();
        let archived_threads: Vec<&ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| t.archived)
            .filter(matches_search)
            .collect();
        let total_matches = pinned_threads.len() + regular_threads.len() + archived_threads.len();

        let skeleton_alpha =
            0.35 + 0.35 * (self.anim_epoch.elapsed().as_secs_f32() * 3.8).sin().abs();

        let mut threads_col = div().flex().flex_col().gap_0p5();
        if !self.initial_sync_done {
            for (i, w) in [(0, 148.0), (1, 184.0), (2, 126.0)] {
                threads_col = threads_col.child(
                    div()
                        .id(SharedString::from(format!("sidebar-skel-{i}")))
                        .px_2()
                        .py_2()
                        .child(
                            div()
                                .h(px(10.0))
                                .w(px(w))
                                .rounded_full()
                                .opacity(skeleton_alpha)
                                .bg(rgb(0x1e222e)),
                        ),
                );
            }
        } else {
            if !pinned_threads.is_empty() {
                threads_col = threads_col.child(
                    div()
                        .px_2()
                        .pt_1()
                        .pb_0p5()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0x6b7280))
                        .child("PINNED"),
                );
                for t in &pinned_threads {
                    threads_col = threads_col.child(self.render_thread_row(t, true, cx));
                }
                threads_col = threads_col.child(div().h(px(6.0)));
            }

            if self.sidebar_view_mode == SidebarViewMode::Projects {
                // Grouped by project: show every registered project + any unregistered folder + No Project.
                let mut seen_paths: HashSet<String> = HashSet::new();
                let mut shown_any_group = false;
                for proj in &self.runtime_settings.projects {
                    seen_paths.insert(proj.path.clone());
                    let key = proj.id.clone();
                    let group_threads: Vec<&ThreadSummary> = regular_threads
                        .iter()
                        .copied()
                        .filter(|t| t.worktree.as_deref() == Some(proj.path.as_str()))
                        .collect();
                    let proj_name_matches =
                        searching && proj.name.to_ascii_lowercase().contains(&search_q);
                    if searching && group_threads.is_empty() && !proj_name_matches {
                        continue;
                    }
                    shown_any_group = true;
                    let collapsed = !searching && self.collapsed_projects.contains(&key);
                    let toggle_key = key.clone();
                    let pid_new = proj.id.clone();

                    threads_col = threads_col.child(
                        div()
                            .id(SharedString::from(format!("grp-hdr-{}", proj.id)))
                            .mt_1()
                            .px_1p5()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x151821)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.toggle_project_collapsed(toggle_key.clone(), cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .child(icon(
                                        if collapsed {
                                            Icon::ChevronRight
                                        } else {
                                            Icon::ChevronDown
                                        },
                                        11.0,
                                        0x6b7280,
                                    ))
                                    .child(icon(Icon::Folder, 12.5, 0x60a5fa))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(0xd1d5db))
                                            .child(proj.name.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("grp-new-{}", proj.id)))
                                    .flex_shrink_0()
                                    .size(px(20.0))
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(rgb(0x232736)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.select_project(Some(pid_new.clone()), cx);
                                        }),
                                    )
                                    .child(icon(Icon::Plus, 12.0, 0x8b92a5)),
                            ),
                    );
                    if !collapsed {
                        if group_threads.is_empty() {
                            threads_col = threads_col.child(
                                div()
                                    .pl_6()
                                    .py_1()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0x4b5262))
                                    .child("No sessions"),
                            );
                        } else {
                            for t in group_threads {
                                threads_col = threads_col.child(
                                    div().pl_3().child(self.render_thread_row(t, false, cx)),
                                );
                            }
                        }
                    }
                }

                // Threads from any unregistered folder paths (never hide them).
                let orphan_threads: Vec<&ThreadSummary> = regular_threads
                    .iter()
                    .copied()
                    .filter(|t| {
                        t.worktree
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|w| !w.is_empty() && !seen_paths.contains(w))
                    })
                    .collect();
                if !orphan_threads.is_empty() {
                    shown_any_group = true;
                    threads_col = threads_col.child(
                        div()
                            .mt_1p5()
                            .px_2()
                            .py_1()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0x6b7280))
                            .child("OTHER FOLDERS"),
                    );
                    for t in orphan_threads {
                        threads_col =
                            threads_col.child(div().pl_3().child(self.render_thread_row(t, true, cx)));
                    }
                }

                // No Project group (always accessible when not filtering, or when matches exist).
                let no_proj_threads: Vec<&ThreadSummary> = regular_threads
                    .iter()
                    .copied()
                    .filter(|t| t.worktree.as_deref().map(str::trim).unwrap_or("").is_empty())
                    .collect();
                let show_no_project = !searching || !no_proj_threads.is_empty();
                let np_key = "__no_project__".to_string();
                let np_collapsed = !searching && self.collapsed_projects.contains(&np_key);
                if show_no_project {
                    shown_any_group = true;
                    threads_col = threads_col.child(
                        div()
                            .id("grp-hdr-no-project")
                            .mt_1()
                            .px_1p5()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x151821)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.toggle_project_collapsed(np_key.clone(), cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .child(icon(
                                        if np_collapsed {
                                            Icon::ChevronRight
                                        } else {
                                            Icon::ChevronDown
                                        },
                                        11.0,
                                        0x6b7280,
                                    ))
                                    .child(icon(Icon::MessageSquare, 12.0, 0x8b92a5))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(0x9ca3af))
                                            .child("No Project"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("grp-new-no-project")
                                    .flex_shrink_0()
                                    .size(px(20.0))
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(rgb(0x232736)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.select_project(None, cx);
                                        }),
                                    )
                                    .child(icon(Icon::Plus, 12.0, 0x8b92a5)),
                            ),
                    );
                    if !np_collapsed {
                        for t in no_proj_threads {
                            threads_col = threads_col
                                .child(div().pl_3().child(self.render_thread_row(t, false, cx)));
                        }
                    }
                }
                if searching && !shown_any_group && pinned_threads.is_empty() && archived_threads.is_empty() {
                    threads_col = threads_col.child(
                        div()
                            .px_2p5()
                            .py_3()
                            .text_xs()
                            .text_color(rgb(0x525866))
                            .child("No matching sessions"),
                    );
                }
            } else if pinned_threads.is_empty() && regular_threads.is_empty() {
                threads_col = threads_col.child(
                    div()
                        .px_2p5()
                        .py_2()
                        .text_xs()
                        .text_color(rgb(0x525866))
                        .child(if searching {
                            "No matching sessions"
                        } else {
                            "No sessions yet"
                        }),
                );
            } else {
                // Unified / mixed inbox: all sessions across all projects & No Project together.
                for t in &regular_threads {
                    threads_col = threads_col.child(self.render_thread_row(t, true, cx));
                }
            }
        }

        if !archived_threads.is_empty() {
            let count = archived_threads.len();
            threads_col = threads_col.child(
                div()
                    .id("toggle-archived-section")
                    .mt_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x161922)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.0))
                    .text_color(rgb(0x6b7280))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.show_archived = !this.show_archived;
                            cx.notify();
                        }),
                    )
                    .child(format!("Archived ({count})"))
                    .child(icon(
                        if self.show_archived {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        },
                        12.0,
                        0x6b7280,
                    )),
            );
            if self.show_archived || searching {
                for t in &archived_threads {
                    threads_col = threads_col.child(self.render_thread_row(t, true, cx));
                }
            }
        }

        let status_color = if self.daemon_online {
            0x10b981
        } else {
            0xf59e0b
        };

        div()
            .w(px(self.sidebar_width_px))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(0x0c0d11))
            .border_r_1()
            .border_color(rgb(0x1c1e26))
            .flex()
            .flex_col()
            // Clean macOS traffic-light bar: right-aligned sidebar collapse toggle
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .pl(px(78.0))
                    .pr_2p5()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_1()
                    .child(
                        div()
                            .id("sidebar-collapse-btn")
                            .size(px(26.0))
                            .rounded_md()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(rgb(0x1a1d27)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.set_sidebar_open(false, cx);
                                }),
                            )
                            .child(icon(Icon::PanelLeft, 15.0, 0x8b92a5)),
                    ),
            )
            // Dedicated Dive brand row cleanly aligned with sidebar content column
            .child(
                div()
                    .flex_shrink_0()
                    .px_3p5()
                    .pb_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::DiveMark, 17.0, 0x38bdf8))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf3f4f6))
                            .child("Dive"),
                    ),
            )
            // Sleek Search + Folder (Add Project) + New Session toolbar
            .child(
                div()
                    .flex_shrink_0()
                    .px_2p5()
                    .pb_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .id("sidebar-search-bar")
                            .flex_1()
                            .min_w_0()
                            .h(px(30.0))
                            .px_2()
                            .rounded_lg()
                            .bg(if searching {
                                rgb(0x161923)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| s.bg(rgb(0x151821)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("sidebar-search-icon")
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.focus_session_search(window, cx);
                                        }),
                                    )
                                    .child(icon(
                                        Icon::Search,
                                        14.5,
                                        if searching { 0xd1d5db } else { 0x8b92a5 },
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .child(self.sidebar_search_input.clone()),
                            )
                            .when(searching, |el| {
                                el.child(
                                    div()
                                        .id("sidebar-search-clear")
                                        .flex_shrink_0()
                                        .size(px(18.0))
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x252a3a)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.clear_sidebar_search(window, cx);
                                            }),
                                        )
                                        .child(icon(Icon::X, 11.5, 0x8b92a5)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .id("sidebar-add-project")
                                    .size(px(28.0))
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(0x1a1d27)))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.open_add_project_picker(cx);
                                        }),
                                    )
                                    .child(icon(Icon::Folder, 15.0, 0x8b92a5)),
                            )
                            .child(
                                div()
                                    .id("header-new-thread")
                                    .size(px(28.0))
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(0x1a1d27)))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.create_new_thread(cx);
                                            this.focus_prompt(window, cx);
                                        }),
                                    )
                                    .child(icon(Icon::SquarePen, 15.0, 0x8b92a5)),
                            ),
                    ),
            )
            // Calm sidebar section header (view mode is configured in Settings -> General -> Sidebar)
            .child(
                div()
                    .flex_shrink_0()
                    .px_3p5()
                    .pb_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0x6b7280))
                            .child(if searching {
                                format!("Search Results ({total_matches})")
                            } else {
                                match self.sidebar_view_mode {
                                    SidebarViewMode::Projects => "Projects".into(),
                                    SidebarViewMode::Sessions => "Sessions".into(),
                                }
                            }),
                    ),
            )
            // Unified or Project-grouped sessions list (all projects always visible)
            .child(
                div()
                    .id("sidebar-threads-scroll")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .px_2p5()
                    .pt_0p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(threads_col),
            )
            // Minimal footer: single clean Settings row + subtle live status dot
            .child(
                div()
                    .flex_shrink_0()
                    .p_2()
                    .border_t_1()
                    .border_color(rgb(0x181a22))
                    .child(
                        div()
                            .id("sidebar-settings-btn")
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if is_settings {
                                rgb(0x1b1e28)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| s.bg(rgb(0x161922)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    let next = match this.settings_open {
                                        None => Some(SettingsTab::General),
                                        Some(_) => None,
                                    };
                                    this.set_settings_open(next, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(icon(
                                        Icon::Settings,
                                        14.0,
                                        if is_settings { 0xf3f4f6 } else { 0x8b92a5 },
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if is_settings {
                                                rgb(0xf3f4f6)
                                            } else {
                                                rgb(0x9ca3af)
                                            })
                                            .child("Settings"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .when(pending_approvals > 0, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(10.0))
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_full()
                                                .bg(rgb(0x451a03))
                                                .text_color(rgb(0xfbbf24))
                                                .child(format!("{pending_approvals}")),
                                        )
                                    })
                                    .child(div().size(px(6.0)).rounded_full().bg(rgb(status_color))),
                            ),
                    ),
            )
    }

    fn render_workspace_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_title_raw = self
            .active_thread
            .and_then(|id| self.threads.iter().find(|t| t.id == id))
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "New Session".into());
        let session_project_label = self.active_session_project_label();
        let in_no_project_mode = session_project_label.is_none();
        let (active_title, title_caret, title_typing) = match self.active_thread {
            Some(tid) => self.rendered_title(tid, &active_title_raw),
            None => (active_title_raw, false, false),
        };
        let active_title_generating =
            self.active_thread.is_some() && self.generating_title == self.active_thread;
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let sidebar_ratio = (self.sidebar_width_px / SIDEBAR_FULL_WIDTH).clamp(0.0, 1.0);
        let topbar_pl = 80.0 - 60.0 * sidebar_ratio;

        let active_model = self.runtime_settings.active_model.clone();
        let effort = self.runtime_settings.reasoning_effort;
        let sandbox_mode = self.runtime_settings.sandbox_mode;
        let (sandbox_icon, sandbox_icon_col, sandbox_text_col) = match sandbox_mode {
            SandboxMode::ReadOnly => (Icon::Eye, 0x60a5fa, 0x93c5fd),
            SandboxMode::WorktreeOnly => (Icon::Shield, 0x34d399, 0x9ca3af),
            SandboxMode::FullAccess => (Icon::AlertTriangle, 0xf59e0b, 0xfbbf24),
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(0x111217))
            // Minimal, serious top header bar
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .pl(px(topbar_pl))
                    .pr_4()
                    .border_b_1()
                    .border_color(rgb(0x1b1d25))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_2()
                            .when(!self.sidebar_open, |el| {
                                el.child(
                                    div()
                                        .id("topbar-expand-sidebar")
                                        .flex_shrink_0()
                                        .size(px(26.0))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(rgb(0x1a1d27)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_sidebar_open(true, cx);
                                            }),
                                        )
                                        .child(icon(Icon::PanelLeft, 15.0, 0x8b92a5)),
                                )
                                .child(
                                    div()
                                        .id("topbar-new-thread")
                                        .flex_shrink_0()
                                        .size(px(26.0))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(rgb(0x1a1d27)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.create_new_thread(cx);
                                            }),
                                        )
                                        .child(icon(Icon::SquarePen, 15.0, 0x8b92a5)),
                                )
                            })
                            .child(
                                div()
                                    .id("topbar-project-chip")
                                    .flex_shrink_0()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(0x1b1e29)))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(if in_no_project_mode {
                                        rgb(0x8b92a5)
                                    } else {
                                        rgb(0x9ca3af)
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| this.toggle_project_menu(cx)),
                                    )
                                    .child(icon(
                                        if in_no_project_mode {
                                            Icon::MessageSquare
                                        } else {
                                            Icon::Folder
                                        },
                                        12.5,
                                        if in_no_project_mode { 0x6b7280 } else { 0x60a5fa },
                                    ))
                                    .child(
                                        session_project_label
                                            .clone()
                                            .unwrap_or_else(|| "No Project".into()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(rgb(0x3f4654))
                                    .child("/"),
                            )
                            .when(active_title_generating, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .opacity(pulse)
                                        .child(icon(Icon::Sparkles, 13.0, 0x38bdf8)),
                                )
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if title_caret && title_typing {
                                        rgb(0xe0f2fe)
                                    } else {
                                        rgb(0xf3f4f6)
                                    })
                                    .child(active_title),
                            )
                            .when(title_caret, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(1.5))
                                        .h(px(14.0))
                                        .rounded_full()
                                        .bg(rgb(0x38bdf8)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap_1()
                            .child(
                                div()
                                    .id("topbar-toggle-terminal")
                                    .size(px(28.0))
                                    .rounded_md()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(if self.terminal_open {
                                        rgb(0x232736)
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .hover(|s| s.bg(rgb(0x1c1f2b)))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.toggle_terminal(window, cx);
                                        }),
                                    )
                                    .child(icon(
                                        Icon::Terminal,
                                        15.0,
                                        if self.terminal_open { 0xf3f4f6 } else { 0x8b92a5 },
                                    )),
                            )
                            .child(
                                div()
                                    .id("topbar-toggle-side-panel")
                                    .size(px(28.0))
                                    .rounded_md()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(if self.side_panel_open {
                                        rgb(0x232736)
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .hover(|s| s.bg(rgb(0x1c1f2b)))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.toggle_side_panel(cx);
                                        }),
                                    )
                                    .child(icon(
                                        Icon::PanelRight,
                                        15.0,
                                        if self.side_panel_open {
                                            0xf3f4f6
                                        } else {
                                            0x8b92a5
                                        },
                                    )),
                            ),
                    ),
            )
            // Inline Rename bar when renaming a session
            .when_some(self.renaming_thread, |el, _tid| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .mx_6()
                        .mt_3()
                        .px_3()
                        .py_1p5()
                        .rounded_lg()
                        .bg(rgb(0x161820))
                        .border_1()
                        .border_color(rgb(0x2c3244))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon(Icon::Pencil, 13.0, 0x9ca3af))
                        .child(self.rename_input.clone())
                        .child(
                            div()
                                .id("rename-save-btn")
                                .flex_shrink_0()
                                .size(px(26.0))
                                .rounded_md()
                                .bg(rgb(0x2563eb))
                                .hover(|s| s.bg(rgb(0x3b82f6)))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        let t = this.rename_input.read(cx).text();
                                        this.commit_rename(t, window, cx);
                                    }),
                                )
                                .child(icon(Icon::Check, 14.0, 0xffffff)),
                        )
                        .child(
                            div()
                                .id("rename-cancel-btn")
                                .flex_shrink_0()
                                .size(px(26.0))
                                .rounded_md()
                                .hover(|s| s.bg(rgb(0x222532)))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.renaming_thread = None;
                                        this.focus_prompt(window, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(icon(Icon::X, 14.0, 0x9ca3af)),
                        ),
                )
            })
            // Optional inline notice banner (animated fade-in + auto fade-out)
            .when_some(self.toast.clone(), |el, (msg, is_err)| {
                let fade_in = anim_progress(self.toast_shown_at, 130.0);
                let fade_out = if !is_err {
                    match self.toast_shown_at {
                        Some(t) if t.elapsed() >= Duration::from_millis(2950) => {
                            let rem = (3300.0 - t.elapsed().as_secs_f32() * 1000.0).max(0.0);
                            (rem / 350.0).clamp(0.0, 1.0)
                        }
                        _ => 1.0,
                    }
                } else {
                    1.0
                };
                el.child(
                    div()
                        .flex_shrink_0()
                        .min_w_0()
                        .overflow_hidden()
                        .mx_6()
                        .mt_3()
                        .px_3p5()
                        .py_2()
                        .rounded_lg()
                        .opacity(fade_in * fade_out)
                        .bg(if is_err { rgb(0x271418) } else { rgb(0x141e2e) })
                        .border_1()
                        .border_color(if is_err {
                            rgba(0xef444455)
                        } else {
                            rgba(0x3b82f644)
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(if is_err { rgb(0xfca5a5) } else { rgb(0xbfdbfe) })
                                .child(msg),
                        )
                        .child(
                            div()
                                .id("dismiss-toast")
                                .flex_shrink_0()
                                .size(px(20.0))
                                .rounded_sm()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(rgba(0xffffff14)))
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.toast = None;
                                        cx.notify();
                                    }),
                                )
                                .child(icon(Icon::X, 12.0, 0x9ca3af)),
                        ),
                )
            })
            // Centered scrollable conversation feed
            .child(self.render_conversation_column(cx))
            // Floating Composer
            .child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .min_w_0()
                    .px_6()
                    .pb_5()
                    .pt_2()
                    .child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(780.0))
                            .min_w_0()
                            .overflow_hidden()
                            .rounded_xl()
                            .bg(rgb(0x161820))
                            .border_1()
                            .border_color(rgb(0x252836))
                            .px_4()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .when(!self.pending_images.is_empty(), |el| {
                                let mut tray = div().flex().flex_row().flex_wrap().gap_2();
                                for p in &self.pending_images {
                                    let pid = p.id;
                                    let preview = p.preview.clone();
                                    let preview_zoom = p.preview.clone();
                                    let label = p
                                        .attachment
                                        .filename
                                        .clone()
                                        .unwrap_or_else(|| "image".into());
                                    let label_zoom = p.attachment.filename.clone();
                                    tray = tray.child(
                                        div()
                                            .relative()
                                            .size(px(62.0))
                                            .rounded_lg()
                                            .overflow_hidden()
                                            .bg(rgb(0x101218))
                                            .border_1()
                                            .border_color(rgb(0x2a2f42))
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "pending-img-zoom-{pid}"
                                                    )))
                                                    .size_full()
                                                    .cursor_pointer()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.lightbox_image = Some((
                                                                preview_zoom.clone(),
                                                                label_zoom.clone(),
                                                            ));
                                                            cx.notify();
                                                        }),
                                                    )
                                                    .child(
                                                        img(preview)
                                                            .size_full()
                                                            .object_fit(ObjectFit::Cover),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "pending-img-rm-{pid}"
                                                    )))
                                                    .absolute()
                                                    .top(px(3.0))
                                                    .right(px(3.0))
                                                    .size(px(18.0))
                                                    .rounded_full()
                                                    .bg(rgba(0x0b0d12d8))
                                                    .hover(|s| s.bg(rgb(0xef4444)))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.remove_pending_image(pid, cx);
                                                        }),
                                                    )
                                                    .child(icon(Icon::X, 10.5, 0xf3f4f6)),
                                            )
                                            .child(
                                                div()
                                                    .absolute()
                                                    .bottom_0()
                                                    .left_0()
                                                    .right_0()
                                                    .px_1()
                                                    .py_0p5()
                                                    .bg(rgba(0x090b10c8))
                                                    .truncate()
                                                    .text_size(px(9.0))
                                                    .text_color(rgb(0xd1d5db))
                                                    .child(label),
                                            ),
                                    );
                                }
                                el.child(tray)
                            })
                            .child(self.prompt_input.clone())
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .gap_1p5()
                                            // Left 1) Paperclip attachment button (images/files)
                                            .child(
                                                div()
                                                    .id("composer-attach-image-btn")
                                                    .flex_shrink_0()
                                                    .h(px(28.0))
                                                    .px_2()
                                                    .rounded_lg()
                                                    .bg(if !self.pending_images.is_empty() {
                                                        rgb(0x1f2638)
                                                    } else {
                                                        rgba(0x00000000)
                                                    })
                                                    .hover(|s| s.bg(rgb(0x222634)))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_center()
                                                    .gap_1()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.open_image_picker(cx);
                                                        }),
                                                    )
                                                    .child(icon(
                                                        Icon::Paperclip,
                                                        15.0,
                                                        if !self.pending_images.is_empty() {
                                                            0x60a5fa
                                                        } else {
                                                            0x8b92a5
                                                        },
                                                    ))
                                                    .when(!self.pending_images.is_empty(), |el| {
                                                        el.child(
                                                            div()
                                                                .text_size(px(11.0))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(rgb(0x93c5fd))
                                                                .child(format!(
                                                                    "{}",
                                                                    self.pending_images.len()
                                                                )),
                                                        )
                                                    }),
                                            )
                                            // Left 2) Subtle Sandbox mode indicator (or No Project pill)
                                            .child(if in_no_project_mode {
                                                div()
                                                    .id("composer-no-project-pill")
                                                    .flex_shrink_0()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_md()
                                                    .hover(|s| s.bg(rgb(0x1f222e)))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_xs()
                                                    .text_color(rgb(0x6b7280))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.toggle_project_menu(cx);
                                                        }),
                                                    )
                                                    .child(icon(Icon::MessageSquare, 12.5, 0x6b7280))
                                                    .child("No Project")
                                                    .into_any_element()
                                            } else {
                                                div()
                                                    .id("composer-sandbox-picker")
                                                    .flex_shrink_0()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_md()
                                                    .bg(if sandbox_mode == SandboxMode::FullAccess {
                                                        rgb(0x2b1d0e)
                                                    } else if self.composer_popover
                                                        == Some(ComposerPopover::Sandbox)
                                                    {
                                                        rgb(0x222634)
                                                    } else {
                                                        rgba(0x00000000)
                                                    })
                                                    .hover(|s| {
                                                        s.bg(if sandbox_mode
                                                            == SandboxMode::FullAccess
                                                        {
                                                            rgb(0x362411)
                                                        } else {
                                                            rgb(0x1f222e)
                                                        })
                                                    })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_xs()
                                                    .font_weight(
                                                        if sandbox_mode == SandboxMode::FullAccess {
                                                            FontWeight::MEDIUM
                                                        } else {
                                                            FontWeight::NORMAL
                                                        },
                                                    )
                                                    .text_color(rgb(sandbox_text_col))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.toggle_composer_popover(
                                                                ComposerPopover::Sandbox,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child(icon(sandbox_icon, 13.0, sandbox_icon_col))
                                                    .child(sandbox_mode.label())
                                                    .into_any_element()
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .flex_shrink_0()
                                            .gap_2()
                                            // Right 1) Unified `[Icon] <Model> <Effort>` display (matches sleek single-row style)
                                            .child({
                                                let brand_color =
                                                    provider_brand_color(self.active_provider());
                                                div()
                                                    .id("composer-model-picker")
                                                    .flex_shrink_0()
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded_lg()
                                                    .bg(if self.composer_popover
                                                        == Some(ComposerPopover::ProviderModel)
                                                    {
                                                        rgb(0x222634)
                                                    } else {
                                                        rgba(0x00000000)
                                                    })
                                                    .hover(|s| s.bg(rgb(0x1f222e)))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.toggle_composer_popover(
                                                                ComposerPopover::ProviderModel,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child(icon(Icon::DiveMark, 14.5, brand_color))
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(0xf3f4f6))
                                                            .child(active_model),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(if effort
                                                                == ReasoningEffort::Off
                                                            {
                                                                rgb(0x525866)
                                                            } else {
                                                                rgb(0x8b92a5)
                                                            })
                                                            .child(effort.label()),
                                                    )
                                            })
                                            // Right 2) Circular Send / Running button
                                            .child(
                                                div()
                                                    .id("composer-send-btn")
                                                    .flex_shrink_0()
                                                    .size(px(30.0))
                                                    .rounded_full()
                                                    .bg(if self.sending_prompt {
                                                        rgb(0xef4444)
                                                    } else {
                                                        rgb(0x2563eb)
                                                    })
                                                    .hover(|s| {
                                                        s.bg(if self.sending_prompt {
                                                            rgb(0xdc2626)
                                                        } else {
                                                            rgb(0x3b82f6)
                                                        })
                                                    })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, window, cx| {
                                                            if this.sending_prompt {
                                                                this.cancel_active_turn(cx);
                                                            } else {
                                                                let text = this
                                                                    .prompt_input
                                                                    .read(cx)
                                                                    .text();
                                                                this.handle_prompt_submit(
                                                                    text, window, cx,
                                                                );
                                                            }
                                                        }),
                                                    )
                                                    .child(if self.sending_prompt {
                                                        icon(Icon::Square, 11.0, 0xffffff)
                                                    } else {
                                                        icon(Icon::ArrowUp, 15.0, 0xffffff)
                                                    }),
                                            ),
                                    ),
                            ),
                    ),
            )
            // Embedded Bottom Terminal Panel (⌘J)
            .when(self.terminal_open, |el| {
                el.child(self.render_bottom_terminal_panel(cx))
            })
    }

    fn render_bottom_terminal_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cwd_label = shorten_home_path(&self.terminal_cwd.to_string_lossy());
        let is_running = self.terminal_rx.is_some();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let term_shortcut =
            format_keystroke_display(self.keybindings.binding(KeybindingAction::ToggleTerminal));

        let mut output_rows = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .font_family("Menlo");

        if self.terminal_entries.is_empty() {
            output_rows = output_rows.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(0x525866))
                    .child(format!(
                        "Integrated shell in {cwd_label} — type a command below and press Enter."
                    )),
            );
        } else {
            for (idx, entry) in self.terminal_entries.iter().enumerate() {
                let mut block = div()
                    .id(SharedString::from(format!("term-entry-{idx}")))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(11.5))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.5))
                                    .text_color(rgb(0x525866))
                                    .child(entry.cwd_display.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(rgb(0x34d399))
                                    .child("$"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0xf3f4f6))
                                    .child(entry.command.clone()),
                            )
                            .when(entry.running, |el| {
                                el.child(icon_rotated(Icon::Loader, 11.5, 0x60a5fa, spin_rad))
                            })
                            .when_some(entry.exit_code.filter(|&c| c != 0), |el, code| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .rounded_sm()
                                        .bg(rgb(0x3a1b20))
                                        .text_size(px(10.0))
                                        .text_color(rgb(0xfca5a5))
                                        .child(format!("exit {code}")),
                                )
                            }),
                    );
                if !entry.output.is_empty() {
                    block = block.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .pl_3()
                            .text_size(px(11.5))
                            .text_color(rgb(0xb8beca))
                            .child(entry.output.trim_end_matches('\n').to_string()),
                    );
                }
                output_rows = output_rows.child(block);
            }
        }

        div()
            .flex_shrink_0()
            .w_full()
            .h(px(220.0))
            .bg(rgb(0x0b0d12))
            .border_t_1()
            .border_color(rgb(0x1f222d))
            .flex()
            .flex_col()
            // Terminal header bar
            .child(
                div()
                    .h(px(30.0))
                    .flex_shrink_0()
                    .px_3()
                    .border_b_1()
                    .border_color(rgb(0x181b24))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .min_w_0()
                            .gap_2()
                            .child(icon(Icon::Terminal, 13.0, 0x38bdf8))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0xe5e7eb))
                                    .child("Terminal"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0x6b7280))
                                    .child(cwd_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap_1()
                            .when(is_running, |el| {
                                el.child(
                                    div()
                                        .id("term-stop-btn")
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(0x3a1b20))
                                        .hover(|s| s.bg(rgb(0x4c2128)))
                                        .cursor_pointer()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_size(px(10.5))
                                        .text_color(rgb(0xfca5a5))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.stop_terminal_command(cx);
                                            }),
                                        )
                                        .child(icon(Icon::Square, 9.0, 0xf87171))
                                        .child("Stop"),
                                )
                            })
                            .child(
                                div()
                                    .id("term-clear-btn")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .hover(|s| s.bg(rgb(0x1b1e28)))
                                    .cursor_pointer()
                                    .text_size(px(10.5))
                                    .text_color(rgb(0x6b7280))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.terminal_entries.clear();
                                            cx.notify();
                                        }),
                                    )
                                    .child("Clear"),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x141720))
                                    .text_size(px(10.0))
                                    .text_color(rgb(0x525866))
                                    .child(term_shortcut),
                            )
                            .child(
                                div()
                                    .id("term-close-btn")
                                    .size(px(22.0))
                                    .rounded_sm()
                                    .hover(|s| s.bg(rgb(0x1b1e28)))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.toggle_terminal(window, cx);
                                        }),
                                    )
                                    .child(icon(Icon::X, 12.5, 0x8b92a5)),
                            ),
                    ),
            )
            // Scrollable output viewport
            .child(
                div()
                    .id("terminal-output-scroll")
                    .track_scroll(&self.terminal_scroll)
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .px_3p5()
                    .py_2()
                    .child(output_rows),
            )
            // Command input prompt row
            .child(
                div()
                    .flex_shrink_0()
                    .px_3p5()
                    .py_1p5()
                    .border_t_1()
                    .border_color(rgb(0x171a23))
                    .bg(rgb(0x0d1016))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .font_family("Menlo")
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x34d399))
                            .child("$"),
                    )
                    .child(div().flex_1().min_w_0().child(self.terminal_input.clone())),
            )
    }

    fn render_conversation_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let row_gap = if self.message_style == MessageStyle::Subtle {
            px(12.0)
        } else {
            px(18.0)
        };
        let mut scroll_col = div()
            .id("workspace-scroll")
            .track_scroll(&self.scroll_handle)
            .on_scroll(cx.listener(|_this, _, _, cx| {
                cx.notify();
            }))
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .px_6()
            .py_6()
            .flex()
            .flex_col()
            .items_center()
            .gap(row_gap);

        let is_loading_session =
            self.active_thread.is_some() && self.loading_thread == self.active_thread;

        let mut nav_turns: Vec<(usize, usize, String)> = Vec::new();

        if is_loading_session {
            let spin = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
            let pulse = 0.35 + 0.35 * (self.anim_epoch.elapsed().as_secs_f32() * 3.8).sin().abs();
            scroll_col = scroll_col.child(
                div()
                    .w_full()
                    .max_w(px(780.0))
                    .min_w_0()
                    .pt_4()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(rgb(0x8b92a5))
                            .child(icon_rotated(Icon::Loader, 13.5, 0x60a5fa, spin))
                            .child("Loading session..."),
                    )
                    .child(
                        div()
                            .w_full()
                            .p_3p5()
                            .rounded_lg()
                            .bg(rgb(0x161820))
                            .opacity(pulse)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().h(px(10.0)).w(px(260.0)).rounded_full().bg(rgb(0x252938)))
                            .child(div().h(px(10.0)).w(px(180.0)).rounded_full().bg(rgb(0x212533))),
                    )
                    .child(
                        div()
                            .w_full()
                            .px_1()
                            .opacity(pulse)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().h(px(10.0)).w(px(460.0)).rounded_full().bg(rgb(0x1f2330)))
                            .child(div().h(px(10.0)).w(px(390.0)).rounded_full().bg(rgb(0x1c202c)))
                            .child(div().h(px(10.0)).w(px(310.0)).rounded_full().bg(rgb(0x191d28))),
                    ),
            );
        } else if self.events.is_empty() && self.streaming.is_none() {
            if self.active_thread.is_none() {
                let proj_label = self.active_project().map(|p| p.name.clone());
                let is_no_proj = proj_label.is_none();
                scroll_col = scroll_col.child(
                    div()
                        .mt_24()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(icon(Icon::DiveMark, 30.0, 0x38bdf8))
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xe5e7eb))
                                .child("What are you working on?"),
                        )
                        .child(
                            div()
                                .id("empty-project-badge")
                                .mt_1()
                                .px_2p5()
                                .py_1()
                                .rounded_full()
                                .bg(rgb(0x161820))
                                .border_1()
                                .border_color(rgb(0x232634))
                                .hover(|s| s.bg(rgb(0x1d202b)))
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(0x9ca3af))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.toggle_project_menu(cx)),
                                )
                                .child(icon(
                                    if is_no_proj {
                                        Icon::MessageSquare
                                    } else {
                                        Icon::Folder
                                    },
                                    12.5,
                                    if is_no_proj { 0x8b92a5 } else { 0x60a5fa },
                                ))
                                .child(proj_label.unwrap_or_else(|| "No Project".into()))
                                .child(icon(Icon::ChevronDown, 11.0, 0x6b7280)),
                        ),
                );
            } else {
                scroll_col = scroll_col.child(
                    div()
                        .mt_20()
                        .w_full()
                        .max_w(px(780.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(0x6b7280))
                                .child("No messages in this session yet."),
                        ),
                );
            }
        } else {
            for (idx, ev) in self.events.iter().enumerate() {
                if let ThreadEvent::UserMessage {
                    content, images, ..
                } = ev
                {
                    let turn_num = nav_turns.len();
                    let label = if !content.trim().is_empty() {
                        let first_line = content.lines().next().unwrap_or("").trim();
                        let mut clipped: String = first_line.chars().take(46).collect();
                        if first_line.chars().count() > 46 {
                            clipped.push('…');
                        }
                        clipped
                    } else if !images.is_empty() {
                        format!(
                            "[{} image{}]",
                            images.len(),
                            if images.len() == 1 { "" } else { "s" }
                        )
                    } else {
                        "Message".into()
                    };
                    nav_turns.push((idx, turn_num, label));
                }
                let item_el = match self.message_style {
                    MessageStyle::Standard => {
                        self.render_event_standard(idx, ev, cx).into_any_element()
                    }
                    MessageStyle::Subtle => {
                        self.render_event_subtle(idx, ev, cx).into_any_element()
                    }
                };
                scroll_col = scroll_col.child(
                    div()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex_shrink_0()
                        .child(item_el),
                );
            }
            if let Some(stream) = &self.streaming {
                scroll_col = scroll_col.child(
                    div()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex_shrink_0()
                        .child(self.render_streaming_block(stream, cx)),
                );
            } else if self.sending_prompt {
                let spin = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
                scroll_col = scroll_col.child(
                    div()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex_shrink_0()
                        .px_1()
                        .py_1()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon_rotated(Icon::Loader, 13.0, 0x60a5fa, spin))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x9ca3af))
                                .child("Thinking..."),
                        ),
                );
            }
        }

        // Right-edge horizontal-dash turn minimap rail (matches vertical dash navigation)
        let minimap_rail = if !nav_turns.is_empty() {
            let vp = self.scroll_handle.bounds();
            let offset = self.scroll_handle.offset();
            let mut active_set: HashSet<usize> = HashSet::new();

            if vp.size.height > px(1.0) {
                for (i, (ev_idx, turn_idx, _)) in nav_turns.iter().enumerate() {
                    let next_ev_idx = nav_turns
                        .get(i + 1)
                        .map(|(n, _, _)| *n)
                        .unwrap_or(self.events.len());
                    if let Some(start_b) = self.scroll_handle.bounds_for_item(*ev_idx) {
                        let end_y = self
                            .scroll_handle
                            .bounds_for_item(next_ev_idx.saturating_sub(1))
                            .map(|b| b.bottom())
                            .unwrap_or_else(|| start_b.bottom());
                        let vis_top = start_b.top() + offset.y;
                        let vis_bottom = end_y + offset.y;
                        if vis_bottom >= vp.top() && vis_top <= vp.bottom() {
                            active_set.insert(*turn_idx);
                        }
                    }
                }
            }
            if active_set.is_empty() {
                let fallback = self
                    .last_jumped_turn
                    .filter(|&t| t < nav_turns.len())
                    .unwrap_or(nav_turns.len() - 1);
                active_set.insert(fallback);
            }

            let hovered_preview = self.hovered_nav_turn.and_then(|ht| {
                nav_turns
                    .iter()
                    .find(|(_, t, _)| *t == ht)
                    .map(|(_, t, label)| (*t, label.clone()))
            });

            let mut ticks = div().flex().flex_col().items_end().gap(px(4.0));
            for (ev_idx, turn_idx, _label) in &nav_turns {
                let ev_idx = *ev_idx;
                let turn_idx = *turn_idx;
                let is_hovered = self.hovered_nav_turn == Some(turn_idx);
                let is_active = active_set.contains(&turn_idx);
                let bar_color = if is_hovered {
                    rgb(0xf3f4f6)
                } else if is_active {
                    rgb(0xb4b8c2)
                } else {
                    rgb(0x454852)
                };
                ticks = ticks.child(
                    div()
                        .id(SharedString::from(format!("turn-nav-tick-{turn_idx}")))
                        .px_1p5()
                        .py(px(3.0))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_end()
                        .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                            if *hovering {
                                this.hovered_nav_turn = Some(turn_idx);
                            } else if this.hovered_nav_turn == Some(turn_idx) {
                                this.hovered_nav_turn = None;
                            }
                            cx.notify();
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.jump_to_event_index(ev_idx, turn_idx, cx);
                            }),
                        )
                        .child(
                            div()
                                .w(if is_hovered { px(18.0) } else { px(14.0) })
                                .h(px(3.0))
                                .rounded(px(1.5))
                                .bg(bar_color),
                        ),
                );
            }

            Some(
                div()
                    .absolute()
                    .right(px(10.0))
                    .top_0()
                    .bottom_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .when_some(hovered_preview, |el, (turn_idx, label)| {
                        el.child(
                            div()
                                .max_w(px(210.0))
                                .px_2p5()
                                .py_1p5()
                                .rounded_lg()
                                .bg(rgb(0x161820))
                                .border_1()
                                .border_color(rgba(0xffffff1a))
                                .shadow_lg()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0x60a5fa))
                                        .child(format!("#{}", turn_idx + 1)),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(11.0))
                                        .text_color(rgb(0xd1d5db))
                                        .child(label),
                                ),
                        )
                    })
                    .child(ticks),
            )
        } else {
            None
        };

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(scroll_col)
            .when_some(minimap_rail, |el, rail| el.child(rail))
    }

    fn render_streaming_block(
        &self,
        stream: &ActiveStreamState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let elapsed_s = stream.started_at.elapsed().as_secs_f32();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.2) % std::f32::consts::TAU;
        let pulse = 0.4 + 0.6 * (self.anim_epoch.elapsed().as_secs_f32() * 4.5).sin().abs();
        let caret_alpha = 0.25 + 0.75 * (self.anim_epoch.elapsed().as_secs_f32() * 6.0).sin().abs();

        let reasoning_shown = take_chars(&stream.reasoning_full, stream.reasoning_shown_chars);
        let content_shown = take_chars(&stream.content_full, stream.content_shown_chars);
        let is_answering = !content_shown.is_empty();
        let is_reasoning = !reasoning_shown.is_empty() && !is_answering;
        let any_tool_running = stream.live_tools.iter().any(|t| t.result.is_none());

        let mut col = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_1();

        // 1. Live tool execution rows as each tool runs & finishes in real time
        for (idx, tool) in stream.live_tools.iter().enumerate() {
            let dur = match tool.completed_at {
                Some(done) => done.duration_since(tool.started_at).as_secs_f32(),
                None => tool.started_at.elapsed().as_secs_f32(),
            };
            let row = match &tool.result {
                None => div()
                    .id(SharedString::from(format!("live-tool-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(0x93c5fd))
                    .child(icon_rotated(Icon::Loader, 12.5, 0x60a5fa, spin_rad))
                    .child(format!("Running {}", tool.call.name))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(0x6b7280))
                            .child(format!("{dur:.1}s")),
                    ),
                Some(res) => div()
                    .id(SharedString::from(format!("live-tool-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(if res.is_error {
                        rgb(0xf87171)
                    } else {
                        rgb(0x6b7280)
                    })
                    .child(icon(
                        if res.is_error {
                            Icon::AlertTriangle
                        } else {
                            Icon::Check
                        },
                        12.5,
                        if res.is_error { 0xf87171 } else { 0x34d399 },
                    ))
                    .child(if res.is_error {
                        format!("{} failed", res.name)
                    } else {
                        format!("{} completed", res.name)
                    })
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(0x525866))
                            .child(format!("{dur:.1}s")),
                    ),
            };
            col = col.child(row);
        }

        // 2. Live reasoning header & expandable thinking stream
        if !is_answering || !reasoning_shown.is_empty() {
            let expanded = stream.reasoning_expanded;
            let status_label = if is_answering {
                format!("Thought for {elapsed_s:.1}s")
            } else if any_tool_running {
                format!("Working · {elapsed_s:.1}s")
            } else {
                format!("Thinking · {elapsed_s:.1}s")
            };

            col = col.child(
                div()
                    .id("live-reasoning-toggle")
                    .w_full()
                    .min_w_0()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if let Some(s) = &mut this.streaming {
                                s.reasoning_expanded = !s.reasoning_expanded;
                            }
                            cx.notify();
                        }),
                    )
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(if is_answering {
                                rgb(0x6b7280)
                            } else {
                                rgb(0x9ca3af)
                            })
                            .hover(|s| s.text_color(rgb(0xd1d5db)))
                            .when(!is_answering, |el| {
                                el.child(
                                    div()
                                        .size(px(6.0))
                                        .rounded_full()
                                        .opacity(pulse)
                                        .bg(rgb(0x818cf8)),
                                )
                            })
                            .when(!reasoning_shown.is_empty(), |el| {
                                el.child(icon(
                                    if expanded {
                                        Icon::ChevronDown
                                    } else {
                                        Icon::ChevronRight
                                    },
                                    12.0,
                                    0x6b7280,
                                ))
                            })
                            .child(status_label),
                    )
                    .when(expanded && !reasoning_shown.is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .pl_3()
                                .border_l_1()
                                .border_color(rgb(0x272a38))
                                .text_xs()
                                .text_color(rgb(0x9ca3af))
                                .child(if is_reasoning {
                                    format!("{reasoning_shown}▍")
                                } else {
                                    reasoning_shown
                                }),
                        )
                    }),
            );
        }

        // 3. Live streaming assistant content with softly breathing cursor
        if is_answering {
            let content_card = if self.message_style == MessageStyle::Standard {
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x15171f))
                    .border_1()
                    .border_color(rgb(0x222532))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0x9ca3af))
                            .child("Assistant"),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_sm()
                            .text_color(rgb(0xe5e7eb))
                            .child(content_shown),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .w(px(2.0))
                                    .h(px(13.0))
                                    .rounded_full()
                                    .opacity(caret_alpha)
                                    .bg(rgb(0x60a5fa)),
                            ),
                    )
            } else {
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_sm()
                            .text_color(rgb(0xe5e7eb))
                            .child(content_shown),
                    )
                    .child(
                        div()
                            .w(px(2.0))
                            .h(px(13.0))
                            .rounded_full()
                            .opacity(caret_alpha)
                            .bg(rgb(0x60a5fa)),
                    )
            };
            col = col.child(content_card);
        }

        col
    }

    fn is_local_author(&self, author: &WhaleId) -> bool {
        if author.0 == "local" {
            return true;
        }
        self.profile
            .as_ref()
            .is_some_and(|p| p.whale_id == *author)
    }

    fn resolve_peer_author(&self, author: &WhaleId) -> (String, u32) {
        if let Some(ev) = self
            .presence
            .iter()
            .find(|p| p.profile.whale_id == *author)
        {
            let col = parse_hex_color(&ev.profile.accent_color)
                .unwrap_or_else(|| peer_accent_from_id(author));
            return (ev.profile.display_name.clone(), col);
        }
        (format!("{}…", author.short()), peer_accent_from_id(author))
    }

    /// Multiplayer-aware human message bubble:
    fn render_message_meta_row(
        &self,
        idx: usize,
        content: &str,
        timestamp: DateTime<Utc>,
        align_right: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_hovered = self.hovered_message == Some(idx);
        let just_copied = self
            .copied_message
            .is_some_and(|(copied_idx, _)| copied_idx == idx);
        let visible = is_hovered || just_copied;
        let copy_text = content.to_string();
        let ts_label = format_message_timestamp(timestamp);

        div()
            .w_full()
            .pt_1()
            .px_1()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .when(align_right, |el| el.justify_end())
            .when(!align_right, |el| el.justify_start())
            .gap_2()
            .opacity(if visible { 1.0 } else { 0.0 })
            .child(
                div()
                    .id(SharedString::from(format!("msg-copy-{idx}")))
                    .px_1p5()
                    .py_0p5()
                    .rounded_md()
                    .hover(|s| s.bg(rgb(0x1f222e)))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.5))
                    .text_color(if just_copied {
                        rgb(0x34d399)
                    } else {
                        rgb(0x8b92a5)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.copy_message_content(idx, copy_text.clone(), cx);
                        }),
                    )
                    .child(icon(
                        if just_copied {
                            Icon::Check
                        } else {
                            Icon::Copy
                        },
                        11.0,
                        if just_copied { 0x34d399 } else { 0x8b92a5 },
                    ))
                    .child(if just_copied { "Copied" } else { "Copy" }),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(0x5b6272))
                    .child(ts_label),
            )
    }

    /// - Own messages align right with a calm blue-slate bubble.
    /// - Remote Ocean participants align left with a neutral bubble and accent name tag.
    fn render_user_bubble(
        &self,
        idx: usize,
        author: &WhaleId,
        content: &str,
        images: &[ImageAttachment],
        timestamp: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut inner = div().flex().flex_col().gap_2();
        if !images.is_empty() {
            let mut img_row = div().flex().flex_row().flex_wrap().gap_2();
            for (img_idx, att) in images.iter().enumerate() {
                let key = attachment_cache_key(att);
                let cached = self
                    .image_preview_cache
                    .get(&key)
                    .cloned()
                    .or_else(|| decode_attachment_preview(att));
                if let Some(preview) = cached {
                    let preview_zoom = preview.clone();
                    let label_zoom = att.filename.clone();
                    img_row = img_row.child(
                        div()
                            .id(SharedString::from(format!("msg-img-{idx}-{img_idx}")))
                            .w(px(176.0))
                            .h(px(124.0))
                            .rounded_lg()
                            .overflow_hidden()
                            .bg(rgb(0x0f1219))
                            .border_1()
                            .border_color(rgba(0xffffff1a))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.lightbox_image =
                                        Some((preview_zoom.clone(), label_zoom.clone()));
                                    cx.notify();
                                }),
                            )
                            .child(img(preview).size_full().object_fit(ObjectFit::Cover)),
                    );
                } else {
                    img_row = img_row.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x161b28))
                            .border_1()
                            .border_color(rgb(0x2d3a55))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(rgb(0x9ca3af))
                            .child(icon(Icon::Image, 12.5, 0x93c5fd))
                            .child(
                                att.filename
                                    .clone()
                                    .unwrap_or_else(|| att.media_type.clone()),
                            ),
                    );
                }
            }
            inner = inner.child(img_row);
        }
        if !content.is_empty() {
            inner = inner.child(content.to_string());
        }

        let is_local = self.is_local_author(author);
        let bubble = if is_local {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .justify_end()
                .child(
                    div()
                        .max_w(px(560.0))
                        .min_w_0()
                        .overflow_hidden()
                        .px_4()
                        .py_2p5()
                        .rounded(px(16.0))
                        .rounded_tr(px(4.0))
                        .bg(rgb(0x1e2638))
                        .border_1()
                        .border_color(rgb(0x2d3a55))
                        .text_sm()
                        .text_color(rgb(0xf3f4f6))
                        .child(inner),
                )
                .into_any_element()
        } else {
            let (name, accent) = self.resolve_peer_author(author);
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_start()
                .gap_1()
                .child(
                    div()
                        .px_1()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(div().size(px(6.0)).rounded_full().bg(rgb(accent)))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0x9ca3af))
                                .child(name),
                        ),
                )
                .child(
                    div()
                        .max_w(px(560.0))
                        .min_w_0()
                        .overflow_hidden()
                        .px_4()
                        .py_2p5()
                        .rounded(px(16.0))
                        .rounded_tl(px(4.0))
                        .bg(rgb(0x181b24))
                        .border_1()
                        .border_color(rgb(0x272c3a))
                        .text_sm()
                        .text_color(rgb(0xe5e7eb))
                        .child(inner),
                )
                .into_any_element()
        };

        div()
            .id(SharedString::from(format!("msg-hover-user-{idx}")))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                if *hovering {
                    this.hovered_message = Some(idx);
                } else if this.hovered_message == Some(idx) {
                    this.hovered_message = None;
                }
                cx.notify();
            }))
            .child(bubble)
            .child(self.render_message_meta_row(idx, content, timestamp, is_local, cx))
            .into_any_element()
    }

    /// Standard chat mode: multiplayer speech bubbles and full structured tool/reasoning cards.
    fn render_event_standard(
        &self,
        idx: usize,
        ev: &ThreadEvent,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        match ev {
            ThreadEvent::UserMessage {
                author,
                content,
                images,
                timestamp,
                ..
            } => self.render_user_bubble(idx, author, content, images, *timestamp, cx),

            ThreadEvent::AssistantMessage {
                content,
                reasoning_summary,
                timestamp,
                ..
            } => {
                let expanded = self.is_item_expanded(idx);
                let mut block = div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x15171f))
                    .border_1()
                    .border_color(rgb(0x222532))
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0x9ca3af))
                            .child("Assistant"),
                    );
                if let Some(reasoning) = reasoning_summary {
                    block = block.child(
                        div()
                            .id(SharedString::from(format!("std-reason-{idx}")))
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(rgb(0x131524))
                            .border_1()
                            .border_color(rgb(0x252842))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.toggle_item_expanded(idx, cx)
                                }),
                            )
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0x818cf8))
                                    .child(if expanded {
                                        "Reasoning  (hide)"
                                    } else {
                                        "Reasoning  (show)"
                                    }),
                            )
                            .when(expanded, |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(rgb(0xa5b4fc))
                                        .child(reasoning.clone()),
                                )
                            }),
                    );
                }
                let card = block.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_sm()
                        .text_color(rgb(0xe5e7eb))
                        .child(content.clone()),
                );
                div()
                    .id(SharedString::from(format!("msg-hover-std-asst-{idx}")))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                        if *hovering {
                            this.hovered_message = Some(idx);
                        } else if this.hovered_message == Some(idx) {
                            this.hovered_message = None;
                        }
                        cx.notify();
                    }))
                    .child(card)
                    .child(self.render_message_meta_row(idx, content, *timestamp, false, cx))
                    .into_any_element()
            }

            ThreadEvent::ToolInvoked { call, .. } => div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .p_3()
                .rounded_lg()
                .bg(rgb(0x14161e))
                .border_1()
                .border_color(rgb(0x232735))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0x93c5fd))
                        .child(format!("Tool · {}", call.name)),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_xs()
                        .text_color(rgb(0x9ca3af))
                        .child(call.arguments_json.clone()),
                )
                .into_any_element(),

            ThreadEvent::ToolCompleted { result, .. } => div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .p_3()
                .rounded_lg()
                .bg(rgb(0x12141b))
                .border_1()
                .border_color(if result.is_error {
                    rgba(0xef444444)
                } else {
                    rgba(0x10b98133)
                })
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if result.is_error {
                            rgb(0xfca5a5)
                        } else {
                            rgb(0x6ee7b7)
                        })
                        .child(if result.is_error {
                            format!("{} · error", result.name)
                        } else {
                            format!("{} · completed", result.name)
                        }),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("std-out-{idx}")))
                        .w_full()
                        .min_w_0()
                        .max_h(px(220.0))
                        .overflow_y_scroll()
                        .text_xs()
                        .text_color(rgb(0x9ca3af))
                        .child(result.output.clone()),
                )
                .into_any_element(),

            ThreadEvent::ReasoningDelta { delta, .. } => div()
                .text_xs()
                .text_color(rgb(0x818cf8))
                .child(delta.clone())
                .into_any_element(),
        }
    }

    /// Subtle mode: multiplayer speech bubbles with compact collapsible inline rows
    /// for reasoning and tool executions so answers stay front-and-center.
    fn render_event_subtle(
        &self,
        idx: usize,
        ev: &ThreadEvent,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        match ev {
            ThreadEvent::UserMessage {
                author,
                content,
                images,
                timestamp,
                ..
            } => self.render_user_bubble(idx, author, content, images, *timestamp, cx),

            ThreadEvent::AssistantMessage {
                content,
                reasoning_summary,
                timestamp,
                ..
            } => {
                let expanded = self.is_item_expanded(idx);
                let mut col = div().w_full().min_w_0().flex().flex_col().gap_2().px_1();
                if let Some(reasoning) = reasoning_summary {
                    col = col.child(
                        div()
                            .id(SharedString::from(format!("subtle-reason-{idx}")))
                            .w_full()
                            .min_w_0()
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.toggle_item_expanded(idx, cx)
                                }),
                            )
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(rgb(0x6b7280))
                                    .hover(|s| s.text_color(rgb(0x9ca3af)))
                                    .child(icon(
                                        if expanded {
                                            Icon::ChevronDown
                                        } else {
                                            Icon::ChevronRight
                                        },
                                        12.0,
                                        0x6b7280,
                                    ))
                                    .child("Thought process"),
                            )
                            .when(expanded, |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .pl_3()
                                        .border_l_1()
                                        .border_color(rgb(0x272a38))
                                        .text_xs()
                                        .text_color(rgb(0x9ca3af))
                                        .child(reasoning.clone()),
                                )
                            }),
                    );
                }
                let body = col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_sm()
                        .text_color(rgb(0xe5e7eb))
                        .child(content.clone()),
                );
                div()
                    .id(SharedString::from(format!("msg-hover-subtle-asst-{idx}")))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                        if *hovering {
                            this.hovered_message = Some(idx);
                        } else if this.hovered_message == Some(idx) {
                            this.hovered_message = None;
                        }
                        cx.notify();
                    }))
                    .child(body)
                    .child(self.render_message_meta_row(idx, content, *timestamp, false, cx))
                    .into_any_element()
            }

            ThreadEvent::ToolInvoked { call, .. } => {
                let expanded = self.is_item_expanded(idx);
                div()
                    .id(SharedString::from(format!("subtle-call-{idx}")))
                    .w_full()
                    .min_w_0()
                    .px_1()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.toggle_item_expanded(idx, cx)),
                    )
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(rgb(0x6b7280))
                            .hover(|s| s.text_color(rgb(0x9ca3af)))
                            .child(icon(
                                if expanded {
                                    Icon::ChevronDown
                                } else {
                                    Icon::ChevronRight
                                },
                                12.0,
                                0x6b7280,
                            ))
                            .child(format!("Ran {}", call.name)),
                    )
                    .when(expanded, |el| {
                        el.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .pl_3()
                                .border_l_1()
                                .border_color(rgb(0x242735))
                                .text_xs()
                                .text_color(rgb(0x9ca3af))
                                .child(call.arguments_json.clone()),
                        )
                    })
                    .into_any_element()
            }

            ThreadEvent::ToolCompleted { result, .. } => {
                let expanded = self.is_item_expanded(idx);
                div()
                    .id(SharedString::from(format!("subtle-res-{idx}")))
                    .w_full()
                    .min_w_0()
                    .px_1()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.toggle_item_expanded(idx, cx)),
                    )
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(if result.is_error {
                                rgb(0xf87171)
                            } else {
                                rgb(0x6b7280)
                            })
                            .hover(|s| s.text_color(rgb(0x9ca3af)))
                            .child(icon(
                                if expanded {
                                    Icon::ChevronDown
                                } else {
                                    Icon::ChevronRight
                                },
                                12.0,
                                if result.is_error { 0xf87171 } else { 0x6b7280 },
                            ))
                            .child(if result.is_error {
                                format!("{} failed", result.name)
                            } else {
                                format!("{} completed", result.name)
                            }),
                    )
                    .when(expanded, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("subtle-out-{idx}")))
                                .w_full()
                                .min_w_0()
                                .max_h(px(220.0))
                                .overflow_y_scroll()
                                .pl_3()
                                .border_l_1()
                                .border_color(if result.is_error {
                                    rgba(0xef444455)
                                } else {
                                    rgb(0x242735)
                                })
                                .text_xs()
                                .text_color(rgb(0x9ca3af))
                                .child(result.output.clone()),
                        )
                    })
                    .into_any_element()
            }

            ThreadEvent::ReasoningDelta { delta, .. } => div()
                .px_1()
                .text_xs()
                .text_color(rgb(0x6b7280))
                .child(delta.clone())
                .into_any_element(),
        }
    }

    fn render_settings_modal(
        &self,
        active_tab: SettingsTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tab_item = |tab: SettingsTab, tab_icon: Icon, label: &'static str, cx: &mut Context<Self>| {
            let selected = active_tab == tab;
            div()
                .id(SharedString::from(format!("settings-tab-{label}")))
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected {
                    rgb(0x232631)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(if selected { rgb(0x232631) } else { rgb(0x1a1c24) }))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .text_xs()
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x9ca3af)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.settings_open = Some(tab);
                        cx.notify();
                    }),
                )
                .child(icon(
                    tab_icon,
                    13.5,
                    if selected { 0xf3f4f6 } else { 0x6b7280 },
                ))
                .child(label)
        };

        let section_label = |text: &'static str| {
            div()
                .px_2p5()
                .pt_3()
                .pb_1()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(0x6b7280))
                .child(text)
        };

        let body = match active_tab {
            SettingsTab::General => self.render_settings_general(cx).into_any_element(),
            SettingsTab::Keybindings => self.render_shortcuts_card(cx).into_any_element(),
            SettingsTab::Models => self.render_settings_models(cx).into_any_element(),
            SettingsTab::Ocean => self.render_settings_ocean(cx).into_any_element(),
        };

        let modal_p = anim_progress(self.modal_opened_at, 150.0);
        let dialog_offset_y = (1.0 - modal_p) * 10.0;

        // Full-window dim scrim backdrop (clicking outside closes Settings)
        div()
            .id("settings-modal-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x05060ab8))
            .opacity(modal_p)
            .p_8()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.set_settings_open(None, cx);
                    this.focus_prompt(window, cx);
                }),
            )
            // Centered elevated modal dialog
            .child(
                div()
                    .id("settings-modal-dialog")
                    .mt(px(dialog_offset_y))
                    .w(px(940.0))
                    .max_w_full()
                    .h(px(640.0))
                    .max_h_full()
                    .rounded_2xl()
                    .overflow_hidden()
                    .bg(rgb(0x111216))
                    .border_1()
                    .border_color(rgba(0xffffff1a))
                    .shadow_2xl()
                    .flex()
                    .flex_row()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Left grouped settings rail
                    .child(
                        div()
                            .w(px(212.0))
                            .flex_shrink_0()
                            .h_full()
                            .bg(rgb(0x14151b))
                            .border_r_1()
                            .border_color(rgb(0x21242e))
                            .px_2p5()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(tab_item(SettingsTab::General, Icon::Sliders, "General", cx))
                            .child(tab_item(
                                SettingsTab::Keybindings,
                                Icon::Keyboard,
                                "Keybindings",
                                cx,
                            ))
                            .child(section_label("Agents"))
                            .child(tab_item(SettingsTab::Models, Icon::Layers, "Models", cx))
                            .child(section_label("Connections"))
                            .child(tab_item(SettingsTab::Ocean, Icon::Globe, "Ocean & Dive", cx)),
                    )
                    // Right modal header + scrollable settings content
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .overflow_hidden()
                            // Modal top breadcrumb bar
                            .child(
                                div()
                                    .h(px(48.0))
                                    .flex_shrink_0()
                                    .w_full()
                                    .px_6()
                                    .border_b_1()
                                    .border_color(rgb(0x1f222b))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .text_sm()
                                            .child(
                                                div()
                                                    .text_color(rgb(0x6b7280))
                                                    .child("Settings"),
                                            )
                                            .child(div().text_color(rgb(0x4b5563)).child("/"))
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf3f4f6))
                                                    .child(active_tab.title()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("close-settings-x")
                                            .size(px(26.0))
                                            .rounded_md()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(0x1e212b)))
                                            .text_sm()
                                            .text_color(rgb(0x9ca3af))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.settings_open = None;
                                                    this.focus_prompt(window, cx);
                                                    cx.notify();
                                                }),
                                            )
                                            .child(icon(Icon::X, 14.0, 0x9ca3af)),
                                    ),
                            )
                            // Optional modal toast
                            .when_some(self.toast.clone(), |el, (msg, is_err)| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .min_w_0()
                                        .mx_6()
                                        .mt_3()
                                        .px_3p5()
                                        .py_2()
                                        .rounded_lg()
                                        .bg(if is_err { rgb(0x271418) } else { rgb(0x141e2e) })
                                        .border_1()
                                        .border_color(if is_err {
                                            rgba(0xef444455)
                                        } else {
                                            rgba(0x3b82f644)
                                        })
                                        .text_xs()
                                        .text_color(if is_err {
                                            rgb(0xfca5a5)
                                        } else {
                                            rgb(0xbfdbfe)
                                        })
                                        .child(msg),
                                )
                            })
                            // Scrollable modal content pane
                            .child(
                                div()
                                    .id("settings-content-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .overflow_y_scroll()
                                    .px_7()
                                    .py_5()
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_5()
                                            .child(body),
                                    ),
                            ),
                    ),
            )
    }

    fn render_pill_switch(id: &'static str, on: bool) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .flex_shrink_0()
            .w(px(34.0))
            .h(px(20.0))
            .p(px(2.0))
            .rounded_full()
            .cursor_pointer()
            .bg(if on { rgb(0x3b82f6) } else { rgb(0x2a2e3b) })
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .when(!on, |el| el.justify_start())
            .child(
                div()
                    .size(px(16.0))
                    .rounded_full()
                    .bg(if on { rgb(0xffffff) } else { rgb(0x9ca3af) }),
            )
    }

    fn render_settings_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let seg_btn = |style: MessageStyle, label: &'static str, cx: &mut Context<Self>| {
            let selected = self.message_style == style;
            div()
                .id(SharedString::from(format!("mode-{label}")))
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected {
                    rgb(0x252a38)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(if selected { rgb(0x252a38) } else { rgb(0x1a1d27) }))
                .text_xs()
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x9ca3af)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.message_style = style;
                        cx.notify();
                    }),
                )
                .child(label)
        };

        let sidebar_view_btn = |mode: SidebarViewMode, label: &'static str, cx: &mut Context<Self>| {
            let selected = self.sidebar_view_mode == mode;
            div()
                .id(SharedString::from(format!("sidebar-view-{label}")))
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected {
                    rgb(0x252a38)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(if selected { rgb(0x252a38) } else { rgb(0x1a1d27) }))
                .text_xs()
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x9ca3af)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.sidebar_view_mode = mode;
                        cx.notify();
                    }),
                )
                .child(label)
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            // Section: Messages
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf3f4f6))
                            .child("Messages"),
                    )
                    .child(
                        div()
                            .rounded_xl()
                            .bg(rgb(0x16181f))
                            .border_1()
                            .border_color(rgb(0x232632))
                            .flex()
                            .flex_col()
                            // Row 1: Message style (compact segmented control)
                            .child(
                                div()
                                    .px_4()
                                    .py_3p5()
                                    .border_b_1()
                                    .border_color(rgb(0x20232e))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf3f4f6))
                                                    .child("Message style"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x6b7280))
                                                    .child("Subtle uses compact inline rows; Standard shows full chat cards."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .p_0p5()
                                            .rounded_lg()
                                            .bg(rgb(0x101218))
                                            .border_1()
                                            .border_color(rgb(0x222532))
                                            .flex()
                                            .flex_row()
                                            .gap_0p5()
                                            .child(seg_btn(MessageStyle::Subtle, "Subtle", cx))
                                            .child(seg_btn(MessageStyle::Standard, "Standard", cx)),
                                    ),
                            )
                            // Row 2: Reasoning default expansion (native macOS pill switch)
                            .child(
                                div()
                                    .px_4()
                                    .py_3p5()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf3f4f6))
                                                    .child("Expand reasoning by default"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x6b7280))
                                                    .child("Automatically expand DeepSeek reasoning blocks in threads."),
                                            ),
                                    )
                                    .child(
                                        Self::render_pill_switch(
                                            "toggle-default-reasoning",
                                            self.expand_reasoning_by_default,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.expand_reasoning_by_default =
                                                    !this.expand_reasoning_by_default;
                                                this.expanded_items.clear();
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
            // Section: Sidebar
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf3f4f6))
                            .child("Sidebar"),
                    )
                    .child(
                        div()
                            .rounded_xl()
                            .bg(rgb(0x16181f))
                            .border_1()
                            .border_color(rgb(0x232632))
                            .flex()
                            .flex_col()
                            // Row 1: Sidebar view (Projects vs Sessions)
                            .child(
                                div()
                                    .px_4()
                                    .py_3p5()
                                    .border_b_1()
                                    .border_color(rgb(0x20232e))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf3f4f6))
                                                    .child("Sidebar view"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x6b7280))
                                                    .child("Projects groups sessions under project folders; Sessions shows a flat unified list."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .p_0p5()
                                            .rounded_lg()
                                            .bg(rgb(0x101218))
                                            .border_1()
                                            .border_color(rgb(0x222532))
                                            .flex()
                                            .flex_row()
                                            .gap_0p5()
                                            .child(sidebar_view_btn(
                                                SidebarViewMode::Projects,
                                                "Projects",
                                                cx,
                                            ))
                                            .child(sidebar_view_btn(
                                                SidebarViewMode::Sessions,
                                                "Sessions",
                                                cx,
                                            )),
                                    ),
                            )
                            // Row 2: Show sidebar
                            .child(
                                div()
                                    .px_4()
                                    .py_3p5()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf3f4f6))
                                                    .child("Show sidebar"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x6b7280))
                                                    .child("Toggle session navigation rail on the left (⌘B)."),
                                            ),
                                    )
                                    .child(
                                        Self::render_pill_switch(
                                            "toggle-sidebar-setting",
                                            self.sidebar_open,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.set_sidebar_open(!this.sidebar_open, cx);
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
    }

    fn render_shortcuts_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let recording = self.recording_keybinding;
        let has_any_custom = self.keybindings.has_any_custom();

        let mut custom_rows = div().flex().flex_col().gap_1p5();
        for action in KeybindingAction::ALL {
            let is_rec = recording == Some(action);
            let is_custom = self.keybindings.is_customized(action);
            let display_key = format_keystroke_display(self.keybindings.binding(action));

            custom_rows = custom_rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(rgb(0x1d202b))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(0xd1d5db)).child(action.label()))
                            .when(is_custom, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(0x172554))
                                        .text_size(px(9.5))
                                        .text_color(rgb(0x93c5fd))
                                        .child("Custom"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap_1p5()
                            .when(is_custom && !is_rec, |el| {
                                el.child(
                                    div()
                                        .id(SharedString::from(format!("kb-reset-{}", action.id())))
                                        .size(px(22.0))
                                        .rounded_md()
                                        .hover(|s| s.bg(rgb(0x232736)))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.reset_keybinding(action, cx);
                                            }),
                                        )
                                        .child(icon(Icon::RotateCcw, 11.5, 0x8b92a5)),
                                )
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("kb-edit-{}", action.id())))
                                    .px_2p5()
                                    .py_0p5()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if is_rec {
                                        rgb(0x1e3a5f)
                                    } else {
                                        rgb(0x11131a)
                                    })
                                    .border_1()
                                    .border_color(if is_rec {
                                        rgb(0x3b82f6)
                                    } else {
                                        rgb(0x252836)
                                    })
                                    .hover(|s| {
                                        s.bg(if is_rec { rgb(0x1e3a5f) } else { rgb(0x1b1f2c) })
                                    })
                                    .text_size(px(11.0))
                                    .text_color(if is_rec {
                                        rgb(0xbfdbfe)
                                    } else {
                                        rgb(0xd1d5db)
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, window, cx| {
                                            if this.recording_keybinding == Some(action) {
                                                this.recording_keybinding = None;
                                            } else {
                                                this.recording_keybinding = Some(action);
                                                window.focus(&this.focus_handle, cx);
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    .child(if is_rec {
                                        "Press shortcut... (Esc to cancel)".to_string()
                                    } else {
                                        display_key
                                    }),
                            ),
                    ),
            );
        }

        let builtin_rows: [(&str, &str); 5] = [
            ("Back to workspace / dismiss", "Esc"),
            ("Send message / run command", "Enter / ⌘ Enter"),
            ("Switch session or settings tab 1–4", "⌘ 1 · ⌘ 2 · ⌘ 3 · ⌘ 4"),
            ("Word / line edit in input", "⌥ ⌫ · ⌘ ⌫ · ⌥ ←/→ · ⌘ ←/→"),
            ("Undo / Redo in input", "⌘ Z  /  ⌘ ⇧ Z"),
        ];
        let mut builtin_list = div().flex().flex_col().gap_1();
        for (action, keys) in builtin_rows {
            builtin_list = builtin_list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .py_1()
                    .border_b_1()
                    .border_color(rgb(0x1d202b))
                    .child(div().text_xs().text_color(rgb(0x9ca3af)).child(action))
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(rgb(0x11131a))
                            .border_1()
                            .border_color(rgb(0x222532))
                            .text_size(px(10.5))
                            .text_color(rgb(0x6b7280))
                            .child(keys),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgb(0x232634))
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xf3f4f6))
                                            .child("Custom Shortcuts"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x6b7280))
                                            .child("Click any keycap to record a new shortcut (requires ⌘, ⌃, ⌥, or F-key)."),
                                    ),
                            )
                            .when(has_any_custom, |el| {
                                el.child(
                                    div()
                                        .id("kb-reset-all")
                                        .flex_shrink_0()
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x1b1e2a))
                                        .border_1()
                                        .border_color(rgb(0x292d3e))
                                        .hover(|s| s.bg(rgb(0x232738)))
                                        .cursor_pointer()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(rgb(0xd1d5db))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.reset_all_keybindings(cx);
                                            }),
                                        )
                                        .child(icon(Icon::RotateCcw, 11.5, 0x9ca3af))
                                        .child("Reset All"),
                                )
                            }),
                    )
                    .child(custom_rows),
            )
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x13151c))
                    .border_1()
                    .border_color(rgb(0x1f222e))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x9ca3af))
                            .child("Built-in Editing Shortcuts"),
                    )
                    .child(builtin_list),
            )
    }

    fn render_settings_models(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current_effort = self.runtime_settings.reasoning_effort;
        let current_sandbox = self.runtime_settings.sandbox_mode;
        let active_provider_id = self.runtime_settings.active_provider_id.clone();
        let active_model = self.runtime_settings.active_model.clone();
        let can_delete = self.runtime_settings.providers.len() > 1;

        let effort_btn = |effort: ReasoningEffort, cx: &mut Context<Self>| {
            let selected = current_effort == effort;
            div()
                .id(SharedString::from(format!("set-effort-{}", effort.label())))
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected {
                    rgb(0x252a38)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(if selected { rgb(0x252a38) } else { rgb(0x1a1d27) }))
                .text_xs()
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x9ca3af)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.set_reasoning_effort(effort, false, cx);
                    }),
                )
                .child(effort.label())
        };

        let sandbox_btn = |mode: SandboxMode, cx: &mut Context<Self>| {
            let selected = current_sandbox == mode;
            let is_full = mode == SandboxMode::FullAccess;
            div()
                .id(SharedString::from(format!("set-sandbox-{}", mode.label())))
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected && is_full {
                    rgb(0x3a2410)
                } else if selected {
                    rgb(0x252a38)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| {
                    s.bg(if selected && is_full {
                        rgb(0x3a2410)
                    } else if selected {
                        rgb(0x252a38)
                    } else {
                        rgb(0x1a1d27)
                    })
                })
                .text_xs()
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected && is_full {
                    rgb(0xfbbf24)
                } else if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x9ca3af)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.set_sandbox_mode(mode, false, cx);
                    }),
                )
                .child(mode.label())
        };

        let mut provider_cards = div().flex().flex_col().gap_2();
        for provider in &self.runtime_settings.providers {
            let is_active = provider.id == active_provider_id;
            let is_editing = self.editing_provider_id.as_deref() == Some(provider.id.as_str());
            let is_local = provider_is_local_no_key(provider);
            let is_custom = provider.preset_id.is_none();
            let pid_use = provider.id.clone();
            let pid_del = provider.id.clone();
            let p_for_edit = provider.clone();

            let mut model_chips = div().flex().flex_row().flex_wrap().gap_1p5();
            for m in &provider.models {
                let m_selected = is_active && *m == active_model;
                let pid_click = provider.id.clone();
                let m_click = m.clone();
                model_chips = model_chips.child(
                    div()
                        .id(SharedString::from(format!("pm-{}-{}", provider.id, m)))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if m_selected {
                            rgb(0x1e3a5f)
                        } else {
                            rgb(0x1b1e29)
                        })
                        .border_1()
                        .border_color(if m_selected {
                            rgb(0x3b82f6)
                        } else {
                            rgb(0x282c3c)
                        })
                        .hover(|s| s.bg(if m_selected { rgb(0x1e3a5f) } else { rgb(0x232736) }))
                        .text_size(px(11.0))
                        .text_color(if m_selected {
                            rgb(0xbfdbfe)
                        } else {
                            rgb(0xd1d5db)
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.select_provider(
                                    pid_click.clone(),
                                    Some(m_click.clone()),
                                    false,
                                    cx,
                                );
                            }),
                        )
                        .child(m.clone()),
                );
            }

            let key_label = if provider.has_api_key {
                "Key saved"
            } else if is_local {
                "Local"
            } else {
                "No key"
            };
            let key_color = if provider.has_api_key {
                0x34d399
            } else if is_local {
                0x38bdf8
            } else {
                0x6b7280
            };

            provider_cards = provider_cards.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(if is_active {
                        rgb(0x181c26)
                    } else {
                        rgb(0x13151c)
                    })
                    .border_1()
                    .border_color(if is_editing {
                        rgb(0x3b82f6)
                    } else if is_active {
                        rgb(0x2f3b54)
                    } else {
                        rgb(0x212430)
                    })
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_wrap()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xf3f4f6))
                                            .child(provider.name.clone()),
                                    )
                                    .when(is_active, |el| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(0x172554))
                                                .text_size(px(10.0))
                                                .text_color(rgb(0x93c5fd))
                                                .child("Active"),
                                        )
                                    })
                                    .when(
                                        provider.protocol == ProviderProtocol::Anthropic,
                                        |el| {
                                            el.child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded_md()
                                                    .bg(rgb(0x2a1f3d))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(0xc4b5fd))
                                                    .child("Anthropic API"),
                                            )
                                        },
                                    )
                                    .when(is_custom, |el| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(0x20232f))
                                                .text_size(px(10.0))
                                                .text_color(rgb(0x9ca3af))
                                                .child("Custom"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(key_color))
                                            .child(key_label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_shrink_0()
                                    .gap_1p5()
                                    .when(!is_active, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "use-prov-{}",
                                                    provider.id
                                                )))
                                                .px_2()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(0x1f2433))
                                                .hover(|s| s.bg(rgb(0x282f42)))
                                                .cursor_pointer()
                                                .text_size(px(11.0))
                                                .text_color(rgb(0xd1d5db))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.select_provider(
                                                            pid_use.clone(),
                                                            None,
                                                            false,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child("Use"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "edit-prov-{}",
                                                provider.id
                                            )))
                                            .size(px(24.0))
                                            .rounded_md()
                                            .hover(|s| s.bg(rgb(0x242836)))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    this.load_provider_into_form(
                                                        &p_for_edit,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(icon(Icon::Pencil, 12.5, 0x9ca3af)),
                                    )
                                    .when(can_delete, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "del-prov-{}",
                                                    provider.id
                                                )))
                                                .size(px(24.0))
                                                .rounded_md()
                                                .hover(|s| s.bg(rgb(0x3a1b20)))
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.delete_provider(pid_del.clone(), cx);
                                                    }),
                                                )
                                                .child(icon(Icon::Trash, 12.5, 0xf87171)),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(rgb(0x6b7280))
                            .child(provider.base_url.clone()),
                    )
                    .child(model_chips),
            );
        }

        // Common provider preset catalog (2-column grid + Custom Provider tile)
        let current_filter = self.provider_preset_filter;
        let filtered_presets: Vec<ProviderPreset> = builtin_provider_presets()
            .into_iter()
            .filter(|p| current_filter.matches(p.category))
            .collect();

        let is_adding_custom =
            self.editing_provider_id.is_none() && self.editing_provider_preset_id.is_none();

        enum CatalogTile {
            Preset(ProviderPreset),
            Custom,
        }
        let mut catalog_tiles: Vec<CatalogTile> = filtered_presets
            .into_iter()
            .map(CatalogTile::Preset)
            .collect();
        catalog_tiles.push(CatalogTile::Custom);

        let mut preset_grid = div().flex().flex_col().gap_2();
        for pair in catalog_tiles.chunks(2) {
            let mut row = div().flex().flex_row().gap_2().w_full();
            for tile in pair {
                match tile {
                    CatalogTile::Preset(preset) => {
                        let already_added = self.runtime_settings.providers.iter().any(|p| {
                            p.preset_id.as_deref() == Some(preset.id.as_str())
                                || p.id == preset.id
                        });
                        let is_selected = self.editing_provider_id.is_none()
                            && self.editing_provider_preset_id.as_deref()
                                == Some(preset.id.as_str());
                        let preset_click = preset.clone();
                        row = row.child(
                            div()
                                .id(SharedString::from(format!("preset-tile-{}", preset.id)))
                                .flex_1()
                                .min_w_0()
                                .px_3()
                                .py_2p5()
                                .rounded_lg()
                                .cursor_pointer()
                                .bg(if is_selected {
                                    rgb(0x1b2336)
                                } else {
                                    rgb(0x13151d)
                                })
                                .border_1()
                                .border_color(if is_selected {
                                    rgb(0x3b82f6)
                                } else if already_added {
                                    rgb(0x252c3b)
                                } else {
                                    rgb(0x202330)
                                })
                                .hover(|s| s.bg(rgb(0x1a1e2c)))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        this.select_provider_preset(&preset_click, window, cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(0xf3f4f6))
                                                        .child(preset.name.clone()),
                                                )
                                                .when(
                                                    preset.protocol == ProviderProtocol::Anthropic,
                                                    |el| {
                                                        el.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .px_1()
                                                                .py_0p5()
                                                                .rounded_sm()
                                                                .bg(rgb(0x2a1f3d))
                                                                .text_size(px(9.5))
                                                                .text_color(rgb(0xc4b5fd))
                                                                .child("Anthropic"),
                                                        )
                                                    },
                                                ),
                                        )
                                        .child(if already_added {
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_0p5()
                                                .text_size(px(10.0))
                                                .text_color(rgb(0x34d399))
                                                .child(icon(Icon::Check, 11.0, 0x34d399))
                                                .child("Added")
                                                .into_any_element()
                                        } else {
                                            icon(Icon::Plus, 12.0, 0x6b7280).into_any_element()
                                        }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(rgb(0x6b7280))
                                        .child(preset.description.clone()),
                                ),
                        );
                    }
                    CatalogTile::Custom => {
                        row = row.child(
                            div()
                                .id("preset-tile-custom")
                                .flex_1()
                                .min_w_0()
                                .px_3()
                                .py_2p5()
                                .rounded_lg()
                                .cursor_pointer()
                                .bg(if is_adding_custom {
                                    rgb(0x1b2336)
                                } else {
                                    rgb(0x141722)
                                })
                                .border_1()
                                .border_color(if is_adding_custom {
                                    rgb(0x3b82f6)
                                } else {
                                    rgb(0x2c3347)
                                })
                                .hover(|s| s.bg(rgb(0x1c2130)))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.start_custom_provider_form(window, cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .child(icon(Icon::Plus, 12.5, 0x60a5fa))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(0x93c5fd))
                                                        .child("Custom Provider"),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(rgb(0x6b7280))
                                        .child("Any OpenAI-compatible or Anthropic URL"),
                                ),
                        );
                    }
                }
            }
            if pair.len() == 1 {
                row = row.child(div().flex_1().min_w_0());
            }
            preset_grid = preset_grid.child(row);
        }

        let filter_btn = |filter: ProviderPresetFilter, cx: &mut Context<Self>| {
            let selected = current_filter == filter;
            div()
                .id(SharedString::from(format!("preset-filter-{}", filter.label())))
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected {
                    rgb(0x252a38)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(if selected { rgb(0x252a38) } else { rgb(0x1a1d27) }))
                .text_size(px(11.0))
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x9ca3af)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.provider_preset_filter = filter;
                        cx.notify();
                    }),
                )
                .child(filter.label())
        };

        let current_protocol = self.editing_provider_protocol;
        let protocol_btn = |proto: ProviderProtocol, cx: &mut Context<Self>| {
            let selected = current_protocol == proto;
            div()
                .id(SharedString::from(format!("set-proto-{}", proto.short_label())))
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected {
                    rgb(0x252a38)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(if selected { rgb(0x252a38) } else { rgb(0x1a1d27) }))
                .text_xs()
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x9ca3af)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.set_editing_provider_protocol(proto, cx);
                    }),
                )
                .child(proto.label())
        };

        let form_heading = match (&self.editing_provider_id, &self.editing_provider_preset_id) {
            (Some(id), _) => format!("Edit Provider ({id})"),
            (None, Some(pid)) => {
                let pname = find_provider_preset(pid)
                    .map(|p| p.name)
                    .unwrap_or_else(|| pid.clone());
                format!("Add {pname}")
            }
            (None, None) => "Add Custom Provider".to_string(),
        };

        let current_form_models: HashSet<String> = self
            .model_input
            .read(cx)
            .text()
            .split([',', '\n'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let spin_angle = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let fetching = self.fetching_provider_models;

        let mut discovered_chips = div().flex().flex_row().flex_wrap().gap_1p5();
        for m in self.discovered_models.iter().take(24) {
            let in_input = current_form_models.contains(m);
            let m_click = m.clone();
            discovered_chips = discovered_chips.child(
                div()
                    .id(SharedString::from(format!("disc-model-{m}")))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if in_input {
                        rgb(0x1e3a5f)
                    } else {
                        rgb(0x141721)
                    })
                    .border_1()
                    .border_color(if in_input {
                        rgb(0x3b82f6)
                    } else {
                        rgb(0x282c3c)
                    })
                    .hover(|s| s.bg(if in_input { rgb(0x1e3a5f) } else { rgb(0x202536) }))
                    .text_size(px(10.5))
                    .text_color(if in_input {
                        rgb(0xbfdbfe)
                    } else {
                        rgb(0x9ca3af)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.toggle_discovered_model_in_form(m_click.clone(), window, cx);
                        }),
                    )
                    .child(if in_input {
                        format!("✓ {m}")
                    } else {
                        format!("+ {m}")
                    }),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_5()
            // Section 1: Execution Defaults (Effort & Sandbox)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf3f4f6))
                            .child("Execution"),
                    )
                    .child(
                        div()
                            .rounded_xl()
                            .bg(rgb(0x16181f))
                            .border_1()
                            .border_color(rgb(0x232632))
                            .flex()
                            .flex_col()
                            // Reasoning effort row
                            .child(
                                div()
                                    .px_4()
                                    .py_3p5()
                                    .border_b_1()
                                    .border_color(rgb(0x20232e))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf3f4f6))
                                                    .child("Reasoning effort"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x6b7280))
                                                    .child("Controls thinking depth sent to reasoning-capable models."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .p_0p5()
                                            .rounded_lg()
                                            .bg(rgb(0x101218))
                                            .border_1()
                                            .border_color(rgb(0x222532))
                                            .flex()
                                            .flex_row()
                                            .gap_0p5()
                                            .children(
                                                ReasoningEffort::ALL
                                                    .into_iter()
                                                    .map(|e| effort_btn(e, cx)),
                                            ),
                                    ),
                            )
                            // Sandbox mode row
                            .child(
                                div()
                                    .px_4()
                                    .py_3p5()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf3f4f6))
                                                    .child("Sandbox mode"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(
                                                        if current_sandbox == SandboxMode::FullAccess {
                                                            rgb(0xfbbf24)
                                                        } else {
                                                            rgb(0x6b7280)
                                                        },
                                                    )
                                                    .child(current_sandbox.description()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .p_0p5()
                                            .rounded_lg()
                                            .bg(rgb(0x101218))
                                            .border_1()
                                            .border_color(rgb(0x222532))
                                            .flex()
                                            .flex_row()
                                            .gap_0p5()
                                            .children(
                                                SandboxMode::ALL
                                                    .into_iter()
                                                    .map(|m| sandbox_btn(m, cx)),
                                            ),
                                    ),
                            ),
                    ),
            )
            // Section 2: Configured Providers
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xf3f4f6))
                                    .child(format!(
                                        "Configured Providers ({})",
                                        self.runtime_settings.providers.len()
                                    )),
                            )
                            .child(
                                div()
                                    .id("new-provider-btn")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x1b1e2a))
                                    .border_1()
                                    .border_color(rgb(0x292d3e))
                                    .hover(|s| s.bg(rgb(0x232738)))
                                    .cursor_pointer()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(rgb(0xd1d5db))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.start_custom_provider_form(window, cx);
                                        }),
                                    )
                                    .child(icon(Icon::Plus, 12.5, 0xd1d5db))
                                    .child("Custom Provider"),
                            ),
                    )
                    .child(provider_cards),
            )
            // Section 3: Add Provider (Common Presets + Custom)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xf3f4f6))
                                    .child("Add Provider"),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .p_0p5()
                                    .rounded_lg()
                                    .bg(rgb(0x101218))
                                    .border_1()
                                    .border_color(rgb(0x222532))
                                    .flex()
                                    .flex_row()
                                    .gap_0p5()
                                    .children(
                                        ProviderPresetFilter::ALL
                                            .into_iter()
                                            .map(|f| filter_btn(f, cx)),
                                    ),
                            ),
                    )
                    .child(preset_grid),
            )
            // Section 4: Configure / Add Provider Form
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgb(0x232634))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xf3f4f6))
                                    .child(form_heading),
                            )
                            .child(
                                div()
                                    .id("models-save-btn")
                                    .flex_shrink_0()
                                    .px_3p5()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(rgb(0x2563eb))
                                    .hover(|s| s.bg(rgb(0x3b82f6)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0xffffff))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.save_provider_form(window, cx);
                                        }),
                                    )
                                    .child("Save & Activate"),
                            ),
                    )
                    // API Protocol selector
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x9ca3af))
                                            .child("API Protocol"),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .p_0p5()
                                            .rounded_lg()
                                            .bg(rgb(0x101218))
                                            .border_1()
                                            .border_color(rgb(0x222532))
                                            .flex()
                                            .flex_row()
                                            .gap_0p5()
                                            .children(
                                                ProviderProtocol::ALL
                                                    .into_iter()
                                                    .map(|proto| protocol_btn(proto, cx)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(0x6b7280))
                                    .child(current_protocol.description()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(0x9ca3af)).child("Provider Name"))
                            .child(self.provider_name_input.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(0x9ca3af)).child("Base URL"))
                            .child(self.base_url_input.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(0x9ca3af)).child("API Key"))
                            .child(self.api_key_input.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x9ca3af))
                                            .child("Models (comma-separated)"),
                                    )
                                    .child(
                                        div()
                                            .id("fetch-provider-models-btn")
                                            .px_2()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(rgb(0x1b1e2a))
                                            .border_1()
                                            .border_color(rgb(0x2a2f42))
                                            .hover(|s| s.bg(rgb(0x232838)))
                                            .cursor_pointer()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(11.0))
                                            .text_color(if fetching {
                                                rgb(0x93c5fd)
                                            } else {
                                                rgb(0xd1d5db)
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.fetch_provider_models_for_form(cx);
                                                }),
                                            )
                                            .child(if fetching {
                                                icon_rotated(
                                                    Icon::Loader,
                                                    11.5,
                                                    0x60a5fa,
                                                    spin_angle,
                                                )
                                            } else {
                                                icon(Icon::RefreshCw, 11.5, 0x9ca3af)
                                            })
                                            .child(if fetching {
                                                "Fetching..."
                                            } else {
                                                "Fetch Models"
                                            }),
                                    ),
                            )
                            .child(self.model_input.clone())
                            .when(!self.discovered_models.is_empty(), |el| {
                                el.child(
                                    div()
                                        .pt_1()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(rgb(0x6b7280))
                                                .child(format!(
                                                    "Discovered models (click to toggle, showing {} of {}):",
                                                    self.discovered_models.len().min(24),
                                                    self.discovered_models.len()
                                                )),
                                        )
                                        .child(discovered_chips),
                                )
                            }),
                    ),
            )
    }

    /// Dedicated Ocean & Dive tab inside Settings: all Whale identity, live presence roster,
    /// Island relays, Zero-Trust Peer ACLs, and Host Approvals live cleanly here.
    fn render_settings_ocean(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let whale_id_full = self
            .profile
            .as_ref()
            .map(|p| p.whale_id.to_string())
            .unwrap_or_else(|| "Daemon starting...".into());
        let whale_id_copy = whale_id_full.clone();

        let mut presence_rows = div().flex().flex_col().gap_1p5();
        if self.presence.is_empty() {
            presence_rows = presence_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x6b7280))
                    .child("No active Ocean peers discovered yet."),
            );
        } else {
            for ev in &self.presence {
                let (state_text, dot_col) = match ev.activity {
                    WhaleActivity::DivingIn => ("Joined", 0x38bdf8),
                    WhaleActivity::Idle => ("Idle", 0x10b981),
                    WhaleActivity::DeepThinking => ("Reasoning", 0x818cf8),
                    WhaleActivity::Working => ("Working", 0x34d399),
                    WhaleActivity::AwaitingApproval => ("Approval Needed", 0xf59e0b),
                    WhaleActivity::ServingInference => ("Serving Inference", 0x22d3ee),
                };
                presence_rows = presence_rows.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(0x13151c))
                        .border_1()
                        .border_color(rgb(0x222532))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(div().size(px(6.5)).rounded_full().bg(rgb(dot_col)))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(0xf3f4f6))
                                        .child(ev.profile.display_name.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0x6b7280))
                                        .child(format!("{}...", ev.profile.whale_id.short())),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x9ca3af))
                                .child(state_text),
                        ),
                );
            }
        }

        let mut peer_rows = div().flex().flex_col().gap_2();
        if self.peers.is_empty() {
            peer_rows = peer_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x6b7280))
                    .child("Zero-trust default: no external peers are authorized."),
            );
        } else {
            for grant in &self.peers {
                let peer_to_revoke = grant.peer.clone();
                let caps: Vec<&str> = grant
                    .capabilities
                    .iter()
                    .map(|c| match c {
                        Capability::Presence => "Presence",
                        Capability::Inference => "Inference",
                        Capability::Collaborate => "Collaborate",
                        Capability::Delegate => "Delegate",
                    })
                    .collect();
                peer_rows = peer_rows.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(0x13151c))
                        .border_1()
                        .border_color(rgb(0x222532))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0xe5e7eb))
                                        .child(format!("{}...", grant.peer.short())),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0x93c5fd))
                                        .child(caps.join(" · ")),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("revoke-{}", grant.peer.short())))
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(rgb(0x271418))
                                .hover(|s| s.bg(rgb(0x3a1b20)))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(0xfca5a5))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.revoke_peer(peer_to_revoke.clone(), cx)
                                    }),
                                )
                                .child("Revoke"),
                        ),
                );
            }
        }

        let mut approval_rows = div().flex().flex_col().gap_2();
        let pending: Vec<_> = self
            .approvals
            .iter()
            .filter(|(_, d)| *d == ApprovalDecision::Pending)
            .collect();
        if pending.is_empty() {
            approval_rows = approval_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x6b7280))
                    .child("No pending remote execution approvals."),
            );
        } else {
            for (req, _) in pending {
                let req_id = req.id;
                approval_rows = approval_rows.child(
                    div()
                        .p_3()
                        .rounded_lg()
                        .bg(rgb(0x221b0e))
                        .border_1()
                        .border_color(rgba(0xf59e0b55))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xfde68a))
                                .child(format!("{} — {}", req.action, req.summary)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("app-ok-{req_id}")))
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x059669))
                                        .text_xs()
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.decide_approval(
                                                    req_id,
                                                    ApprovalDecision::Approved,
                                                    cx,
                                                )
                                            }),
                                        )
                                        .child("Approve"),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("app-no-{req_id}")))
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x991b1b))
                                        .text_xs()
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.decide_approval(
                                                    req_id,
                                                    ApprovalDecision::Denied,
                                                    cx,
                                                )
                                            }),
                                        )
                                        .child("Deny"),
                                ),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_5()
            // Local Whale Node card
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgb(0x232634))
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xf3f4f6))
                                    .child("Dive Whale Identity & Ocean Mesh"),
                            )
                            .child(
                                div()
                                    .id("copy-whale-id")
                                    .size(px(26.0))
                                    .rounded_md()
                                    .hover(|s| s.bg(rgb(0x242836)))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                whale_id_copy.clone(),
                                            ));
                                            this.toast =
                                                Some(("Copied WhaleId to clipboard.".into(), false));
                                            cx.notify();
                                        }),
                                    )
                                    .child(icon(Icon::Copy, 13.5, 0x9ca3af)),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(0x9ca3af))
                            .child(whale_id_full),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x6b7280))
                            .child(format!(
                                "Status: {} · Connected Islands: {} · Transport: Iroh QUIC + TLS 1.3",
                                if self.daemon_online { "Online" } else { "Starting" },
                                self.islands.len()
                            )),
                    ),
            )
            // Live Ocean Presence Roster (dedicated, serious, non-pixel)
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgb(0x232634))
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf3f4f6))
                            .child("Active Ocean Nodes"),
                    )
                    .child(presence_rows),
            )
            // Zero-Trust Peer Access card
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgb(0x232634))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf3f4f6))
                            .child("Zero-Trust Peer Capabilities"),
                    )
                    .child(peer_rows)
                    .child(self.peer_input.clone())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                div()
                                    .id("ocean-grant-infer")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(rgb(0x1b2436))
                                    .hover(|s| s.bg(rgb(0x232f47)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0x93c5fd))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.grant_peer_role(
                                                RolePreset::InferenceOnly,
                                                window,
                                                cx,
                                            )
                                        }),
                                    )
                                    .child("Grant Inference"),
                            )
                            .child(
                                div()
                                    .id("ocean-grant-collab")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(rgb(0x142a24))
                                    .hover(|s| s.bg(rgb(0x1a3830)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0x6ee7b7))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.grant_peer_role(
                                                RolePreset::Collaborator,
                                                window,
                                                cx,
                                            )
                                        }),
                                    )
                                    .child("Grant Collaborate"),
                            )
                            .child(
                                div()
                                    .id("ocean-grant-delegate")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(rgb(0x261d34))
                                    .hover(|s| s.bg(rgb(0x322645)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(0xc4b5fd))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.grant_peer_role(
                                                RolePreset::TrustedDelegate,
                                                window,
                                                cx,
                                            )
                                        }),
                                    )
                                    .child("Grant Delegate"),
                            ),
                    ),
            )
            // Host Approvals card
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgb(0x232634))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf3f4f6))
                            .child("Host Approvals"),
                    )
                    .child(approval_rows),
            )
    }
    fn render_thread_menu_overlay(
        &self,
        thread_id: ThreadId,
        anchor: MenuAnchor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let summary = self.threads.iter().find(|t| t.id == thread_id).cloned();
        let pinned = summary.as_ref().is_some_and(|s| s.pinned);
        let archived = summary.as_ref().is_some_and(|s| s.archived);
        let shared = summary.as_ref().is_some_and(|s| s.shared_in_ocean);
        let title_preview = summary
            .as_ref()
            .map(|s| s.title.clone())
            .unwrap_or_else(|| "Session".into());

        let menu_row = |id: &'static str, row_icon: Icon, label: &'static str, destructive: bool| {
            div()
                .id(id)
                .w_full()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .hover(|s| {
                    s.bg(if destructive {
                        rgb(0x2a1418)
                    } else {
                        rgb(0x202431)
                    })
                })
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .text_xs()
                .text_color(if destructive {
                    rgb(0xf87171)
                } else {
                    rgb(0xe5e7eb)
                })
                .child(icon(
                    row_icon,
                    13.0,
                    if destructive { 0xf87171 } else { 0x8b92a5 },
                ))
                .child(label)
        };

        let divider = || div().my_1().h(px(1.0)).w_full().bg(rgb(0x222532));

        let menu_card = div()
            .id("thread-action-popover")
            .w(px(220.0))
            .p_1p5()
            .rounded_xl()
            .bg(rgb(0x161820))
            .border_1()
            .border_color(rgba(0xffffff1c))
            .shadow_2xl()
            .flex()
            .flex_col()
            .gap_0p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .px_2p5()
                    .py_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(0x6b7280))
                    .child(title_preview),
            )
            .child(divider())
            .child(
                menu_row("menu-generate-title", Icon::Sparkles, "Generate title", false)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.generate_thread_title(thread_id, cx)
                        }),
                    ),
            )
            .child(
                menu_row("menu-rename", Icon::Pencil, "Rename", false).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.begin_rename(thread_id, window, cx)
                    }),
                ),
            )
            .child(
                menu_row(
                    "menu-pin",
                    Icon::Pin,
                    if pinned { "Unpin" } else { "Pin" },
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_pin_thread(thread_id, !pinned, cx)
                    }),
                ),
            )
            .child(
                menu_row(
                    "menu-share",
                    Icon::Globe,
                    if shared {
                        "Local only"
                    } else {
                        "Share in Ocean"
                    },
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_share_thread(thread_id, !shared, cx)
                    }),
                ),
            )
            .child(divider())
            .child(
                menu_row("menu-duplicate", Icon::Copy, "Duplicate", false).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| this.duplicate_thread(thread_id, cx)),
                ),
            )
            .child(
                menu_row("menu-copy-id", Icon::Copy, "Copy ID", false).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.thread_menu = None;
                        cx.write_to_clipboard(ClipboardItem::new_string(thread_id.0.to_string()));
                        this.show_toast("Copied thread ID to clipboard.", false, cx);
                    }),
                ),
            )
            .child(
                menu_row(
                    "menu-archive",
                    Icon::Archive,
                    if archived { "Restore" } else { "Archive" },
                    false,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_archive_thread(thread_id, !archived, cx)
                    }),
                ),
            )
            .child(divider())
            .child(
                menu_row("menu-delete", Icon::Trash, "Delete", true).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| this.delete_thread(thread_id, cx)),
                ),
            );

        let menu_p = anim_progress(self.menu_opened_at, 115.0);
        let menu_glide = (1.0 - menu_p) * 6.0;
        let positioned = match anchor {
            MenuAnchor::Sidebar => div()
                .absolute()
                .left(px(self.sidebar_width_px.max(20.0) - 8.0))
                .top(px((self.thread_menu_y - menu_glide).max(40.0)))
                .opacity(menu_p)
                .child(menu_card),
        };

        div()
            .id("thread-menu-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.thread_menu = None;
                    this.menu_opened_at = None;
                    cx.notify();
                }),
            )
            .child(positioned)
    }

    fn render_composer_popover_overlay(
        &self,
        popover: ComposerPopover,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card = match popover {
            ComposerPopover::ProviderModel => {
                let active_pid = self.runtime_settings.active_provider_id.clone();
                let active_model = self.runtime_settings.active_model.clone();
                let active_models = self
                    .active_provider()
                    .map(|p| p.models.clone())
                    .unwrap_or_default();

                let mut provider_list = div().flex().flex_col().gap_0p5();
                for p in &self.runtime_settings.providers {
                    let selected = p.id == active_pid;
                    let is_local = provider_is_local_no_key(p);
                    let pid = p.id.clone();
                    provider_list = provider_list.child(
                        div()
                            .id(SharedString::from(format!("pop-prov-{}", p.id)))
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if selected {
                                rgb(0x212636)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| s.bg(rgb(0x232838)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.select_provider(pid.clone(), None, false, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_2()
                                    .child(
                                        div()
                                            .size(px(5.5))
                                            .rounded_full()
                                            .bg(if p.has_api_key {
                                                rgb(0x34d399)
                                            } else if is_local {
                                                rgb(0x38bdf8)
                                            } else {
                                                rgb(0x6b7280)
                                            }),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .font_weight(if selected {
                                                FontWeight::MEDIUM
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(0xf3f4f6))
                                            .child(p.name.clone()),
                                    )
                                    .when(p.protocol == ProviderProtocol::Anthropic, |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(0x2a1f3d))
                                                .text_size(px(9.5))
                                                .text_color(rgb(0xc4b5fd))
                                                .child("Anthropic"),
                                        )
                                    }),
                            )
                            .when(selected, |el| el.child(icon(Icon::Check, 13.0, 0x60a5fa))),
                    );
                }

                let mut model_list = div().flex().flex_col().gap_0p5();
                for m in active_models {
                    let selected = m == active_model;
                    let m_click = m.clone();
                    model_list = model_list.child(
                        div()
                            .id(SharedString::from(format!("pop-model-{m}")))
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if selected {
                                rgb(0x212636)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| s.bg(rgb(0x232838)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.select_model(m_click.clone(), true, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(if selected {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(rgb(0xe5e7eb))
                                    .child(m),
                            )
                            .when(selected, |el| el.child(icon(Icon::Check, 13.0, 0x60a5fa))),
                    );
                }

                div()
                    .id("composer-popover-card")
                    .w(px(300.0))
                    .p_2()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgba(0xffffff1c))
                    .shadow_2xl()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px_2p5()
                            .pt_0p5()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0x6b7280))
                                    .child("PROVIDER"),
                            )
                            .child(
                                div()
                                    .id("pop-manage-providers")
                                    .size(px(22.0))
                                    .rounded_md()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(rgb(0x232838)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.composer_popover = None;
                                            this.set_settings_open(Some(SettingsTab::Models), cx);
                                        }),
                                    )
                                    .child(icon(Icon::Settings, 12.5, 0x8b92a5)),
                            ),
                    )
                    .child(provider_list)
                    .child(div().my_0p5().h(px(1.0)).w_full().bg(rgb(0x222532)))
                    .child(
                        div()
                            .px_2p5()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x6b7280))
                            .child("MODEL"),
                    )
                    .child(model_list)
                    .child(div().my_0p5().h(px(1.0)).w_full().bg(rgb(0x222532)))
                    .child(
                        div()
                            .px_2p5()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x6b7280))
                            .child("EFFORT"),
                    )
                    .child({
                        let current_effort = self.runtime_settings.reasoning_effort;
                        let mut strip = div()
                            .p_0p5()
                            .rounded_lg()
                            .bg(rgb(0x101218))
                            .border_1()
                            .border_color(rgb(0x222532))
                            .flex()
                            .flex_row()
                            .gap_0p5();
                        for eff in ReasoningEffort::ALL {
                            let selected = eff == current_effort;
                            strip = strip.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "pop-inline-eff-{}",
                                        eff.label()
                                    )))
                                    .flex_1()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if selected {
                                        rgb(0x252a38)
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .hover(|s| {
                                        s.bg(if selected {
                                            rgb(0x252a38)
                                        } else {
                                            rgb(0x1a1d27)
                                        })
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(10.5))
                                    .font_weight(if selected {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if selected {
                                        rgb(0xf3f4f6)
                                    } else {
                                        rgb(0x8b92a5)
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.set_reasoning_effort(eff, false, cx);
                                        }),
                                    )
                                    .child(eff.label()),
                            );
                        }
                        strip
                    })
                    .child(div().my_0p5().h(px(1.0)).w_full().bg(rgb(0x222532)))
                    .child(
                        div()
                            .id("pop-add-provider")
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x232838)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(rgb(0x93c5fd))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.composer_popover = None;
                                    this.set_settings_open(Some(SettingsTab::Models), cx);
                                    this.start_custom_provider_form(window, cx);
                                }),
                            )
                            .child(icon(Icon::Plus, 12.5, 0x60a5fa))
                            .child("Add Provider..."),
                    )
                    .into_any_element()
            }

            ComposerPopover::Effort => {
                let current = self.runtime_settings.reasoning_effort;
                let mut rows = div().flex().flex_col().gap_0p5();
                for effort in ReasoningEffort::ALL {
                    let selected = effort == current;
                    let desc = match effort {
                        ReasoningEffort::Off => "Disable reasoning tokens",
                        ReasoningEffort::Low => "Fast, concise thinking",
                        ReasoningEffort::Medium => "Balanced reasoning depth",
                        ReasoningEffort::High => "Thorough multi-step analysis",
                        ReasoningEffort::Max => "Maximum thinking budget",
                    };
                    rows = rows.child(
                        div()
                            .id(SharedString::from(format!("pop-effort-{}", effort.label())))
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if selected {
                                rgb(0x212636)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| s.bg(rgb(0x232838)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.set_reasoning_effort(effort, true, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if selected {
                                                FontWeight::MEDIUM
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(0xf3f4f6))
                                            .child(effort.label()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(0x6b7280))
                                            .child(desc),
                                    ),
                            )
                            .when(selected, |el| el.child(icon(Icon::Check, 13.0, 0x818cf8))),
                    );
                }

                div()
                    .id("composer-popover-card")
                    .w(px(256.0))
                    .p_2()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgba(0xffffff1c))
                    .shadow_2xl()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px_2p5()
                            .pt_0p5()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(icon(Icon::Zap, 11.5, 0x818cf8))
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0x6b7280))
                                    .child("REASONING EFFORT"),
                            ),
                    )
                    .child(rows)
                    .into_any_element()
            }

            ComposerPopover::Sandbox => {
                let current = self.runtime_settings.sandbox_mode;
                let mut rows = div().flex().flex_col().gap_1();
                for mode in SandboxMode::ALL {
                    let selected = mode == current;
                    let is_full = mode == SandboxMode::FullAccess;
                    let (mode_icon, dot) = match mode {
                        SandboxMode::ReadOnly => (Icon::Eye, 0x60a5fa),
                        SandboxMode::WorktreeOnly => (Icon::Shield, 0x34d399),
                        SandboxMode::FullAccess => (Icon::AlertTriangle, 0xf59e0b),
                    };
                    rows = rows.child(
                        div()
                            .id(SharedString::from(format!("pop-sandbox-{}", mode.label())))
                            .w_full()
                            .px_2p5()
                            .py_2()
                            .rounded_lg()
                            .cursor_pointer()
                            .bg(if selected && is_full {
                                rgb(0x2b1d0e)
                            } else if selected {
                                rgb(0x212636)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| {
                                s.bg(if is_full {
                                    rgb(0x2b1d0e)
                                } else {
                                    rgb(0x232838)
                                })
                            })
                            .flex()
                            .flex_row()
                            .items_start()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.set_sandbox_mode(mode, true, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(icon(mode_icon, 13.0, dot))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if is_full {
                                                        rgb(0xfbbf24)
                                                    } else {
                                                        rgb(0xf3f4f6)
                                                    })
                                                    .child(mode.label()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(0x9ca3af))
                                            .child(mode.description()),
                                    ),
                            )
                            .when(selected, |el| el.child(icon(Icon::Check, 13.0, dot))),
                    );
                }

                div()
                    .id("composer-popover-card")
                    .w(px(312.0))
                    .p_2()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgba(0xffffff1c))
                    .shadow_2xl()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px_2p5()
                            .pt_0p5()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x6b7280))
                            .child("SANDBOX MODE"),
                    )
                    .child(rows)
                    .into_any_element()
            }
        };

        let align_right = matches!(
            popover,
            ComposerPopover::ProviderModel | ComposerPopover::Effort
        );

        let pop_p = anim_progress(self.popover_opened_at, 115.0);
        let term_offset = if self.terminal_open { 220.0 } else { 0.0 };
        let img_offset = if self.pending_images.is_empty() { 0.0 } else { 64.0 };
        let pop_pb = 86.0 + term_offset + img_offset + pop_p * 8.0;

        div()
            .id("composer-popover-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .flex_row()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.composer_popover = None;
                    this.popover_opened_at = None;
                    cx.notify();
                }),
            )
            .when(self.sidebar_width_px > 0.5, |el| {
                el.child(div().w(px(self.sidebar_width_px)).flex_shrink_0())
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px_6()
                    .pb(px(pop_pb))
                    .opacity(pop_p)
                    .flex()
                    .flex_col()
                    .justify_end()
                    .child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(780.0))
                            .flex()
                            .flex_row()
                            .when(align_right, |el| el.justify_end().pr(px(36.0)))
                            .when(!align_right, |el| el.justify_start().pl(px(36.0)))
                            .child(card),
                    ),
            )
            .when(self.side_panel_open, |el| {
                el.child(div().w(px(340.0)).flex_shrink_0())
            })
    }

    fn render_composer_autocomplete_overlay(
        &self,
        trigger: &ActiveTrigger,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let term_offset = if self.terminal_open { 220.0 } else { 0.0 };
        let img_offset = if self.pending_images.is_empty() { 0.0 } else { 64.0 };
        let pb = 98.0 + term_offset + img_offset;

        let mut list = div()
            .id("composer-ac-scroll")
            .max_h(px(236.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5();
        if self.composer_candidates.is_empty() {
            let empty_msg = match trigger.kind {
                TriggerKind::File => {
                    if self.effective_project_dir().is_none() {
                        "Attach a project to reference files with @"
                    } else {
                        "No matching project files"
                    }
                }
                TriggerKind::Skill => "No matching skills",
                TriggerKind::Command => "No matching commands",
            };
            list = list.child(
                div()
                    .px_2p5()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(0x6b7280))
                    .child(empty_msg),
            );
        } else {
            for (idx, item) in self.composer_candidates.iter().enumerate() {
                let selected = idx == self.composer_selected_idx;
                let (row_icon, icon_col) = match item.kind {
                    TriggerKind::File => (Icon::FileCode, 0x60a5fa),
                    TriggerKind::Skill => (Icon::Sparkles, 0xc084fc),
                    TriggerKind::Command => (Icon::CommandIcon, 0x34d399),
                };
                list = list.child(
                    div()
                        .id(SharedString::from(format!("composer-ac-{idx}")))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if selected {
                            rgb(0x212636)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(|s| s.bg(rgb(0x232838)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.accept_composer_candidate(idx, window, cx);
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .min_w_0()
                                .gap_2()
                                .child(icon(row_icon, 13.0, icon_col))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(0xf3f4f6))
                                        .child(item.label.clone()),
                                ),
                        )
                        .when(!item.detail.is_empty(), |el| {
                            el.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0x6b7280))
                                    .child(item.detail.clone()),
                            )
                        }),
                );
            }
        }

        let card = div()
            .id("composer-autocomplete-card")
            .occlude()
            .w(px(420.0))
            .max_h(px(280.0))
            .p_1p5()
            .rounded_xl()
            .bg(rgb(0x161820))
            .border_1()
            .border_color(rgba(0xffffff1c))
            .shadow_2xl()
            .flex()
            .flex_col()
            .gap_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .px_2p5()
                    .pt_0p5()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x6b7280))
                            .child(trigger.kind.heading()),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(0x525866))
                            .child("↑↓ navigate · ⇥ / ↩ select"),
                    ),
            )
            .child(list);

        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(pb))
            .flex()
            .flex_row()
            .when(self.sidebar_width_px > 0.5, |el| {
                el.child(div().w(px(self.sidebar_width_px)).flex_shrink_0())
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_6()
                    .child(div().mx_auto().w_full().max_w(px(780.0)).child(card)),
            )
            .when(self.side_panel_open, |el| {
                el.child(div().w(px(340.0)).flex_shrink_0())
            })
    }

    fn render_project_menu_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_id = self.runtime_settings.active_project_id.clone();
        let no_proj_selected = active_id.is_none();
        let no_proj_count = self.thread_count_for_scope(None);
        let p = anim_progress(self.project_menu_opened_at, 115.0);
        let glide = (1.0 - p) * 6.0;

        let mut project_rows = div().flex().flex_col().gap_0p5();
        if self.runtime_settings.projects.is_empty() {
            project_rows = project_rows.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .text_size(px(11.0))
                    .text_color(rgb(0x6b7280))
                    .child("No project folders added yet"),
            );
        } else {
            for proj in &self.runtime_settings.projects {
                let selected = active_id.as_deref() == Some(proj.id.as_str());
                let pid_select = proj.id.clone();
                let pid_remove = proj.id.clone();
                let count = self.thread_count_for_scope(Some(&proj.path));
                let short_path = shorten_home_path(&proj.path);

                project_rows = project_rows.child(
                    div()
                        .id(SharedString::from(format!("proj-row-{}", proj.id)))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if selected {
                            rgb(0x212636)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(|s| s.bg(rgb(0x232838)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.select_project(Some(pid_select.clone()), cx);
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(icon(
                                    Icon::Folder,
                                    13.5,
                                    if selected { 0x60a5fa } else { 0x8b92a5 },
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(if selected {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(rgb(0xf3f4f6))
                                                .child(proj.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(10.0))
                                                .text_color(rgb(0x6b7280))
                                                .child(short_path),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_shrink_0()
                                .gap_1()
                                .when(count > 0, |el| {
                                    el.child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(0x6b7280))
                                            .child(format!("{count}")),
                                    )
                                })
                                .when(selected, |el| el.child(icon(Icon::Check, 12.5, 0x60a5fa)))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("proj-rm-{}", proj.id)))
                                        .size(px(20.0))
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(rgb(0x3a1b20)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.remove_project(pid_remove.clone(), cx);
                                            }),
                                        )
                                        .child(icon(Icon::X, 11.0, 0x6b7280)),
                                ),
                        ),
                );
            }
        }

        let card = div()
            .id("project-switcher-popover")
            .w(px(292.0))
            .p_2()
            .rounded_xl()
            .bg(rgb(0x161820))
            .border_1()
            .border_color(rgba(0xffffff1c))
            .shadow_2xl()
            .flex()
            .flex_col()
            .gap_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            // No Project mode row
            .child(
                div()
                    .id("proj-mode-none")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if no_proj_selected {
                        rgb(0x212636)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(|s| s.bg(rgb(0x232838)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.select_project(None, cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon(
                                Icon::MessageSquare,
                                13.5,
                                if no_proj_selected { 0x60a5fa } else { 0x8b92a5 },
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if no_proj_selected {
                                                FontWeight::MEDIUM
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(0xf3f4f6))
                                            .child("No Project"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(0x6b7280))
                                            .child("Chat without a workspace"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when(no_proj_count > 0, |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(rgb(0x6b7280))
                                        .child(format!("{no_proj_count}")),
                                )
                            })
                            .when(no_proj_selected, |el| {
                                el.child(icon(Icon::Check, 12.5, 0x60a5fa))
                            }),
                    ),
            )
            .child(div().my_0p5().h(px(1.0)).w_full().bg(rgb(0x222532)))
            .child(
                div()
                    .px_2p5()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0x6b7280))
                    .child("PROJECTS"),
            )
            .child(project_rows)
            .child(div().my_0p5().h(px(1.0)).w_full().bg(rgb(0x222532)))
            .child(
                div()
                    .id("proj-add-folder")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x202431)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(0xd1d5db))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.open_add_project_picker(cx)),
                    )
                    .child(icon(Icon::FolderPlus, 13.5, 0x60a5fa))
                    .child("Add project..."),
            );

        let left_px = if self.sidebar_open {
            self.sidebar_width_px + 16.0
        } else {
            80.0
        };
        let top_px = 48.0 - glide;

        div()
            .id("project-menu-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.project_menu_open = false;
                    this.project_menu_opened_at = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .absolute()
                    .left(px(left_px))
                    .top(px(top_px))
                    .opacity(p)
                    .child(card),
            )
    }

    fn render_right_side_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_tab = self.side_panel_tab;
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let panel_shortcut =
            format_keystroke_display(self.keybindings.binding(KeybindingAction::ToggleSidePanel));

        let tab_btn = |tab: SidePanelTab, label: &'static str, cx: &mut Context<Self>| {
            let selected = active_tab == tab;
            div()
                .id(SharedString::from(format!("side-panel-tab-{label}")))
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(if selected {
                    rgb(0x222634)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(if selected { rgb(0x222634) } else { rgb(0x181b25) }))
                .text_xs()
                .font_weight(if selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected {
                    rgb(0xf3f4f6)
                } else {
                    rgb(0x8b92a5)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.side_panel_tab = tab;
                        if tab == SidePanelTab::Changes {
                            this.refresh_git_changes(cx);
                        } else {
                            cx.notify();
                        }
                    }),
                )
                .child(label)
        };

        let body = match active_tab {
            SidePanelTab::Changes => {
                let has_project = self.effective_project_dir().is_some();
                if !has_project {
                    div()
                        .flex_1()
                        .p_4()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(icon(Icon::FileDiff, 20.0, 0x525866))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x6b7280))
                                .child("Attach a project to inspect Git changes."),
                        )
                        .into_any_element()
                } else {
                    let mut file_rows = div().flex().flex_col().gap_0p5();
                    if self.git_changes.is_empty() && !self.loading_git_changes {
                        file_rows = file_rows.child(
                            div()
                                .px_2()
                                .py_3()
                                .text_xs()
                                .text_color(rgb(0x6b7280))
                                .child("Working tree clean — no uncommitted changes."),
                        );
                    } else {
                        for f in &self.git_changes {
                            let selected =
                                self.selected_diff_file.as_deref() == Some(f.path.as_str());
                            let path_click = f.path.clone();
                            let status_color = match f.status.as_str() {
                                "??" | "A" => 0x34d399,
                                "D" => 0xf87171,
                                _ => 0xfbbf24,
                            };
                            file_rows = file_rows.child(
                                div()
                                    .id(SharedString::from(format!("diff-file-{}", f.path)))
                                    .w_full()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if selected {
                                        rgb(0x1e2433)
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .hover(|s| s.bg(rgb(0x1a1e2b)))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.load_git_file_diff(path_click.clone(), cx);
                                        }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .w(px(18.0))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(status_color))
                                                    .child(f.status.clone()),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(if selected {
                                                        rgb(0xf3f4f6)
                                                    } else {
                                                        rgb(0xd1d5db)
                                                    })
                                                    .child(f.path.clone()),
                                            ),
                                    )
                                    .when(f.added > 0 || f.removed > 0, |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_row()
                                                .gap_1()
                                                .text_size(px(10.0))
                                                .when(f.added > 0, |e| {
                                                    e.child(
                                                        div()
                                                            .text_color(rgb(0x34d399))
                                                            .child(format!("+{}", f.added)),
                                                    )
                                                })
                                                .when(f.removed > 0, |e| {
                                                    e.child(
                                                        div()
                                                            .text_color(rgb(0xf87171))
                                                            .child(format!("-{}", f.removed)),
                                                    )
                                                }),
                                        )
                                    }),
                            );
                        }
                    }

                    let mut diff_lines_col = div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .font_family("Menlo");
                    if self.loading_git_diff {
                        diff_lines_col = diff_lines_col.child(
                            div()
                                .p_2()
                                .text_xs()
                                .text_color(rgb(0x6b7280))
                                .child("Loading diff..."),
                        );
                    } else if self.selected_diff_file.is_some() {
                        for line in self.selected_diff_text.lines().take(320) {
                            let (bg, fg) = if line.starts_with("+++") || line.starts_with("---") {
                                (rgba(0x00000000), rgb(0x8b92a5))
                            } else if line.starts_with('+') {
                                (rgba(0x10b9811e), rgb(0x6ee7b7))
                            } else if line.starts_with('-') {
                                (rgba(0xef44441e), rgb(0xfca5a5))
                            } else if line.starts_with("@@") {
                                (rgba(0x3b82f618), rgb(0x93c5fd))
                            } else {
                                (rgba(0x00000000), rgb(0x9ca3af))
                            };
                            diff_lines_col = diff_lines_col.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .px_2()
                                    .py(px(0.5))
                                    .bg(bg)
                                    .text_size(px(10.5))
                                    .text_color(fg)
                                    .child(if line.is_empty() {
                                        " ".to_string()
                                    } else {
                                        line.to_string()
                                    }),
                            );
                        }
                    }

                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        // Branch + refresh bar
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_3()
                                .py_2()
                                .border_b_1()
                                .border_color(rgb(0x1a1d27))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .min_w_0()
                                        .gap_1p5()
                                        .child(icon(Icon::GitBranch, 12.5, 0x60a5fa))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(0xd1d5db))
                                                .child(
                                                    self.git_branch
                                                        .clone()
                                                        .unwrap_or_else(|| "git".into()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(rgb(0x6b7280))
                                                .child(format!("({})", self.git_changes.len())),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("side-panel-refresh-git")
                                        .size(px(22.0))
                                        .rounded_sm()
                                        .hover(|s| s.bg(rgb(0x1c202c)))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.refresh_git_changes(cx);
                                            }),
                                        )
                                        .child(if self.loading_git_changes {
                                            icon_rotated(Icon::Loader, 12.0, 0x60a5fa, spin_rad)
                                        } else {
                                            icon(Icon::RefreshCw, 12.0, 0x8b92a5)
                                        }),
                                ),
                        )
                        // Changed files list
                        .child(
                            div()
                                .id("side-panel-files-scroll")
                                .max_h(px(210.0))
                                .flex_shrink_0()
                                .overflow_y_scroll()
                                .p_2()
                                .border_b_1()
                                .border_color(rgb(0x1a1d27))
                                .child(file_rows),
                        )
                        // Unified diff viewer
                        .child(
                            div()
                                .id("side-panel-diff-scroll")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .bg(rgb(0x0a0c11))
                                .py_2()
                                .child(diff_lines_col),
                        )
                        .into_any_element()
                }
            }
            SidePanelTab::Activity => {
                let mut rows = div().flex().flex_col().gap_1p5().p_3();
                let mut count = 0usize;
                for ev in &self.events {
                    match ev {
                        ThreadEvent::ToolInvoked {
                            call, timestamp, ..
                        } => {
                            count += 1;
                            rows = rows.child(
                                div()
                                    .p_2p5()
                                    .rounded_lg()
                                    .bg(rgb(0x131620))
                                    .border_1()
                                    .border_color(rgb(0x202433))
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0x93c5fd))
                                                    .child(call.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(0x525866))
                                                    .child(format_message_timestamp(*timestamp)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(10.5))
                                            .text_color(rgb(0x8b92a5))
                                            .child(call.arguments_json.clone()),
                                    ),
                            );
                        }
                        ThreadEvent::ToolCompleted { result, .. } => {
                            count += 1;
                            let preview: String = result.output.chars().take(160).collect();
                            rows = rows.child(
                                div()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(if result.is_error {
                                        rgb(0x241418)
                                    } else {
                                        rgb(0x0f1219)
                                    })
                                    .border_1()
                                    .border_color(if result.is_error {
                                        rgb(0x4b1d24)
                                    } else {
                                        rgb(0x1c202d)
                                    })
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(10.5))
                                            .text_color(if result.is_error {
                                                rgb(0xf87171)
                                            } else {
                                                rgb(0x34d399)
                                            })
                                            .child(icon(
                                                if result.is_error {
                                                    Icon::AlertTriangle
                                                } else {
                                                    Icon::Check
                                                },
                                                11.0,
                                                if result.is_error { 0xf87171 } else { 0x34d399 },
                                            ))
                                            .child(if result.is_error {
                                                format!("{} error", result.name)
                                            } else {
                                                format!("{} result", result.name)
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(0x6b7280))
                                            .child(preview),
                                    ),
                            );
                        }
                        _ => {}
                    }
                }
                if count == 0 {
                    rows = rows.child(
                        div()
                            .py_6()
                            .text_xs()
                            .text_color(rgb(0x6b7280))
                            .child("No tool activity in this session yet."),
                    );
                }
                div()
                    .id("side-panel-activity-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(rows)
                    .into_any_element()
            }
        };

        div()
            .w(px(340.0))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(0x0c0e13))
            .border_l_1()
            .border_color(rgb(0x1c1e26))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .px_3()
                    .border_b_1()
                    .border_color(rgb(0x1c1e26))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(tab_btn(SidePanelTab::Changes, "Changes", cx))
                            .child(tab_btn(SidePanelTab::Activity, "Activity", cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x141720))
                                    .text_size(px(10.0))
                                    .text_color(rgb(0x525866))
                                    .child(panel_shortcut),
                            )
                            .child(
                                div()
                                    .id("side-panel-close")
                                    .size(px(22.0))
                                    .rounded_sm()
                                    .hover(|s| s.bg(rgb(0x1c202c)))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.toggle_side_panel(cx);
                                        }),
                                    )
                                    .child(icon(Icon::X, 12.5, 0x8b92a5)),
                            ),
                    ),
            )
            .child(body)
    }

    fn render_lightbox_overlay(
        &self,
        image: Arc<Image>,
        filename: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("image-lightbox-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x040509d8))
            .p_10()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.lightbox_image = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("image-lightbox-card")
                    .max_w(px(960.0))
                    .max_h(px(640.0))
                    .p_2()
                    .rounded_xl()
                    .bg(rgb(0x12141c))
                    .border_1()
                    .border_color(rgba(0xffffff22))
                    .shadow_2xl()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px_2()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x9ca3af))
                                    .child(filename.unwrap_or_else(|| "Image Preview".into())),
                            )
                            .child(
                                div()
                                    .id("image-lightbox-close")
                                    .size(px(24.0))
                                    .rounded_md()
                                    .hover(|s| s.bg(rgb(0x232736)))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.lightbox_image = None;
                                            cx.notify();
                                        }),
                                    )
                                    .child(icon(Icon::X, 14.0, 0x9ca3af)),
                            ),
                    )
                    .child(
                        img(image)
                            .max_w(px(920.0))
                            .max_h(px(580.0))
                            .rounded_lg()
                            .object_fit(ObjectFit::Contain),
                    ),
            )
    }
}

impl Render for DiveApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let modal_open = self.settings_open.is_some();
        let modal_p = if modal_open {
            anim_progress(self.modal_opened_at, 150.0)
        } else {
            0.0
        };
        let bg_opacity = 1.0 - 0.55 * modal_p;

        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x111217))
            .text_color(rgb(0xf3f4f6))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.attach_image_paths(paths.0.iter().cloned().collect(), cx);
            }))
            .on_action(cx.listener(Self::on_new_thread))
            .on_action(cx.listener(Self::on_focus_session_search))
            .on_action(cx.listener(Self::on_toggle_settings))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_toggle_terminal))
            .on_action(cx.listener(Self::on_toggle_side_panel))
            .on_action(cx.listener(Self::on_focus_composer))
            .on_action(cx.listener(Self::on_toggle_message_style))
            .on_action(cx.listener(Self::on_escape))
            .on_action(cx.listener(Self::on_prev_thread))
            .on_action(cx.listener(Self::on_next_thread))
            .on_action(cx.listener(Self::on_select_slot_1))
            .on_action(cx.listener(Self::on_select_slot_2))
            .on_action(cx.listener(Self::on_select_slot_3))
            .on_action(cx.listener(Self::on_select_slot_4))
            .on_action(cx.listener(Self::on_refresh_daemon))
            .on_action(cx.listener(Self::on_close_window))
            // Underlying Workspace (smoothly dimmed while Settings modal is open)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .size_full()
                    .overflow_hidden()
                    .opacity(bg_opacity)
                    .when(self.sidebar_width_px > 0.5, |el| {
                        el.child(self.render_sidebar(cx))
                    })
                    .child(self.render_workspace_view(cx))
                    .when(self.side_panel_open, |el| {
                        el.child(self.render_right_side_panel(cx))
                    }),
            )
            // Floating project / No Project switcher popover
            .when(self.project_menu_open, |el| {
                el.child(self.render_project_menu_overlay(cx))
            })
            // Floating session `...` action menu
            .when_some(self.thread_menu, |el, (tid, anchor)| {
                el.child(self.render_thread_menu_overlay(tid, anchor, cx))
            })
            // Floating composer autocomplete popup (@ files, $ skills, / commands)
            .when_some(self.composer_trigger.clone(), |el, trigger| {
                el.child(self.render_composer_autocomplete_overlay(&trigger, cx))
            })
            // Floating composer switcher popovers (Provider/Model, Effort, Sandbox)
            .when_some(self.composer_popover, |el, pop| {
                el.child(self.render_composer_popover_overlay(pop, cx))
            })
            // Floating centered Settings modal overlay
            .when_some(self.settings_open, |el, tab| {
                el.child(self.render_settings_modal(tab, cx))
            })
            // Full-size image preview lightbox
            .when_some(self.lightbox_image.clone(), |el, (image, filename)| {
                el.child(self.render_lightbox_overlay(image, filename, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_search_matches_title_project_path_and_id() {
        let now = Utc::now();
        let thread = ThreadSummary {
            id: ThreadId::new(),
            title: "Fix GPUI Sidebar Search".into(),
            worktree: Some("/Users/dev/github/CeteFall/dive".into()),
            shared_in_ocean: false,
            pinned: false,
            archived: false,
            created_at: now,
            updated_at: now,
        };
        let projects = vec![ProjectEntry {
            id: "proj-1".into(),
            name: "Dive Core".into(),
            path: "/Users/dev/github/CeteFall/dive".into(),
        }];

        assert!(thread_matches_search_query(&thread, &projects, ""));
        assert!(thread_matches_search_query(&thread, &projects, "sidebar"));
        assert!(thread_matches_search_query(&thread, &projects, "dive core"));
        assert!(thread_matches_search_query(&thread, &projects, "cetefall"));
        let id_prefix = thread.id.0.to_string()[..6].to_ascii_lowercase();
        assert!(thread_matches_search_query(&thread, &projects, &id_prefix));
        assert!(!thread_matches_search_query(
            &thread,
            &projects,
            "unrelated-xyz"
        ));
    }

    #[test]
    fn formats_compact_relative_active_time() {
        let now = Utc::now();
        assert_eq!(format_relative_active_time(now, now), "now");
        assert_eq!(
            format_relative_active_time(now + chrono::Duration::seconds(30), now),
            "now"
        );
        assert_eq!(
            format_relative_active_time(now - chrono::Duration::minutes(7), now),
            "7m"
        );
        assert_eq!(
            format_relative_active_time(now - chrono::Duration::hours(1), now),
            "1h"
        );
        assert_eq!(
            format_relative_active_time(now - chrono::Duration::days(3), now),
            "3d"
        );
        assert_eq!(
            format_relative_active_time(now - chrono::Duration::days(15), now),
            "2w"
        );
        assert_eq!(
            format_relative_active_time(now - chrono::Duration::days(65), now),
            "2mo"
        );
        assert_eq!(
            format_relative_active_time(now - chrono::Duration::days(400), now),
            "1y"
        );
    }
}

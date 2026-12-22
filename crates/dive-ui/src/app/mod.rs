mod actions;
mod env_actions;
mod helpers;
mod overlays;
mod panels;
mod settings;
mod settings_envs;
mod settings_providers;
mod sidebar;
mod ui_kit;
mod workspace;

use crate::appearance::{AppearanceStore, FontTarget, LinkOpenTarget, ThemePalette};
use crate::browser::{BrowserNavState, SideBrowser};
use crate::composer_triggers::{ActiveTrigger, CompletionCandidate, SkillEntry, discover_skills};
use crate::environments::{
    EnvConnectionStatus, EnvironmentLiveState, EnvironmentStore, RouteHealth,
};
use crate::ipc_client::{IpcClient, SshTunnelManager};
use crate::keybindings::{KeybindingAction, KeybindingStore};
use crate::selectable_text::{TextSelectContext, TextSelection};
use crate::ssh_setup::SshSetupProgress;
use crate::terminal::TerminalView;
use crate::text_input::{
    InputChangedEvent, InputNavEvent, InputPasteImageEvent, InputSubmitEvent, TextInput,
};
use dive_proto::{
    ApprovalDecision, ApprovalRequest, CapabilityGrant, EnvironmentConfig, EnvironmentRoute,
    IslandEndpoint, LOCAL_ENVIRONMENT_ID, PresenceEvent, ProviderProtocol, RouteKind,
    RuntimeSettingsSnapshot, SubagentActivity, SubagentRunStatus, ThreadEvent, ThreadId,
    ThreadSummary, WhaleProfile, WorktreeListSnapshot,
};
use gpui::{
    App, Context, Entity, ExternalPaths, FocusHandle, Focusable, Image, KeyBinding, MouseButton,
    MouseMoveEvent, MouseUpEvent, ScrollHandle, SharedString, Window, actions, div, prelude::*, px,
    rgb,
};
use helpers::*;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

actions!(
    dive_workspace,
    [
        NewThread,
        NewNoProjectThread,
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
        CopySelection,
    ]
);

pub fn bind_workspace_keys(cx: &mut App, kb: &KeybindingStore) {
    let cmd_k_taken = KeybindingAction::ALL
        .into_iter()
        .any(|a| kb.binding(a).eq_ignore_ascii_case("cmd-k"));
    let mut bindings = vec![
        KeyBinding::new("escape", EscapeAction, None),
        KeyBinding::new("alt-cmd-n", NewNoProjectThread, None),
        KeyBinding::new("ctrl-shift-tab", PrevThread, None),
        KeyBinding::new("ctrl-tab", NextThread, None),
        KeyBinding::new("cmd-1", SelectSlot1, None),
        KeyBinding::new("cmd-2", SelectSlot2, None),
        KeyBinding::new("cmd-3", SelectSlot3, None),
        KeyBinding::new("cmd-4", SelectSlot4, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-c", CopySelection, None),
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
        let loaded = KeyBinding::load(
            kb.binding(action_id),
            action_box.boxed_clone(),
            None,
            false,
            None,
            cx,
        )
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

#[derive(Clone)]
pub(super) struct ProviderModelDraft {
    pub(super) input: Entity<TextInput>,
    /// `None` inherits the provider's default `protocol`; `Some(proto)` overrides it (HTTP only).
    pub(super) protocol_override: Option<ProviderProtocol>,
}

pub struct DiveApp {
    focus_handle: FocusHandle,
    ipc: IpcClient,
    managed_daemon: Option<Child>,
    ssh_tunnels: Arc<SshTunnelManager>,
    env_store: EnvironmentStore,
    env_states: HashMap<String, EnvironmentLiveState>,
    thread_envs: HashMap<ThreadId, String>,
    active_env_id: String,
    settings_target_env_id: String,
    selected_env_in_settings: String,
    connect_server_mode: ConnectServerMode,
    env_dialog_open: bool,
    adding_route_for_env_id: Option<String>,
    expanded_env_routes: HashSet<String>,
    env_row_menu: Option<(String, f32, f32)>,
    ssh_setup_force_reinstall: bool,
    ssh_setup_running: bool,
    ssh_setup_progress: Option<SshSetupProgress>,
    ssh_setup_error: Option<String>,
    editing_remote_env_id: Option<String>,
    adding_route_kind: RouteKindChoice,
    probing_env_routes: HashSet<String>,
    syncing_envs: HashSet<String>,
    remote_project_modal_open: bool,
    remote_project_target_env_id: Option<String>,
    bg_env_sync_tick: u64,

    // Navigation & preferences
    settings_open: Option<SettingsTab>,
    sidebar_open: bool,
    sidebar_width_px: f32,
    sidebar_anim: Option<(f32, f32, Instant)>,
    sidebar_view_mode: SidebarViewMode,
    collapsed_projects: HashSet<String>,
    working_section_collapsed: bool,
    snoozed_section_collapsed: bool,
    settled_section_collapsed: bool,
    settled_visible_limit: usize,
    unread_threads: HashSet<ThreadId>,
    sidebar_motion: SidebarMotion,
    thread_menu: Option<(ThreadId, f32, f32)>,
    snooze_menu: Option<(ThreadId, f32, f32)>,
    snooze_menu_opened_at: Option<Instant>,
    composer_popover: Option<ComposerPopover>,
    draft_worktree_target: DraftWorktreeTarget,
    worktree_branch_input: Entity<TextInput>,
    worktrees_snapshot: Option<WorktreeListSnapshot>,
    worktrees_snapshot_root: Option<String>,
    loading_worktrees: bool,
    workspace_worktrees_expanded: bool,
    model_search_input: Entity<TextInput>,
    model_search_query: String,
    model_picker_tab: ModelPickerTab,
    model_picker_idx: usize,
    effort_slider_bounds: Arc<Mutex<Option<(f32, f32)>>>,
    effort_slider_dragging: bool,
    project_menu_open: bool,
    new_session_modal_open: bool,
    new_session_opened_at: Option<Instant>,
    new_session_search_input: Entity<TextInput>,
    new_session_search_query: String,
    new_session_picker_idx: usize,
    new_session_scroll: ScrollHandle,
    renaming_thread: Option<ThreadId>,
    generating_titles: HashSet<ThreadId>,
    message_style: MessageStyle,
    expand_reasoning_by_default: bool,
    expanded_items: HashSet<usize>,
    /// Tracks which long work groups, tool outputs, thinking blocks, or diffs are expanded
    /// beyond their inline preview cap (zero nested vertical scrollboxes).
    expanded_full_items: HashSet<String>,
    scroll_handle: ScrollHandle,
    auto_scroll_pinned: bool,
    pending_scroll_to_bottom: bool,
    last_user_scroll_at: Option<Instant>,
    text_selection: TextSelection,

    // Live daemon state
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
    editing_provider_has_key: bool,
    expanded_provider_id: Option<String>,
    provider_add_open: bool,
    provider_add_mode: ProviderAddMode,
    provider_preset_selected: bool,
    provider_preset_filter: ProviderPresetFilter,
    fetching_provider_models: bool,
    fetch_models_modal_open: bool,
    fetch_models_candidates: Vec<String>,
    fetch_models_picked: HashSet<String>,
    fetch_models_search_query: String,
    fetch_models_import_protocol: Option<ProviderProtocol>,
    fetch_models_error: Option<String>,
    open_model_protocol_row: Option<usize>,
    pending_focus_fetch_search: bool,
    pending_focus_remote_project: bool,
    provider_autosave_seq: u64,
    provider_autosave_dirty: bool,
    provider_autosave_state: ProviderAutosaveState,

    // Streaming & animations (per-thread so multiple sessions run independently)
    active_streams: HashMap<ThreadId, ActiveStreamState>,
    stream_cancels: HashMap<ThreadId, Arc<AtomicBool>>,
    pending_draft_stream_id: Option<ThreadId>,
    title_anims: HashMap<ThreadId, TitleRewriteAnim>,
    modal_opened_at: Option<Instant>,
    popover_opened_at: Option<Instant>,
    project_menu_opened_at: Option<Instant>,
    menu_opened_at: Option<Instant>,
    toast_shown_at: Option<Instant>,
    anim_epoch: Instant,
    anim_loop_active: bool,

    // Interactive inputs
    prompt_input: Entity<TextInput>,
    sidebar_search_input: Entity<TextInput>,
    sidebar_search_query: String,
    rename_input: Entity<TextInput>,
    peer_input: Entity<TextInput>,
    provider_name_input: Entity<TextInput>,
    api_key_input: Entity<TextInput>,
    base_url_input: Entity<TextInput>,
    provider_model_inputs: Vec<ProviderModelDraft>,
    fetch_models_search_input: Entity<TextInput>,
    context_window_input: Entity<TextInput>,
    max_output_tokens_input: Entity<TextInput>,
    acp_command_input: Entity<TextInput>,
    acp_args_input: Entity<TextInput>,
    env_pair_uri_input: Entity<TextInput>,
    ssh_target_input: Entity<TextInput>,
    ssh_port_input: Entity<TextInput>,
    ssh_key_input: Entity<TextInput>,
    env_name_input: Entity<TextInput>,
    env_token_input: Entity<TextInput>,
    env_route_label_input: Entity<TextInput>,
    env_route_addr_input: Entity<TextInput>,
    env_route_extra_input: Entity<TextInput>,
    remote_project_path_input: Entity<TextInput>,

    // Images, files & hover/nav state
    pending_images: Vec<PendingImage>,
    pending_files: Vec<PendingFile>,
    image_preview_cache: HashMap<u64, Arc<Image>>,
    lightbox_image: Option<(Arc<Image>, Option<String>)>,
    next_image_id: u64,
    hovered_thread: Option<ThreadId>,
    hovered_message: Option<usize>,
    copied_message: Option<(usize, Instant)>,
    hovered_nav_turn: Option<usize>,
    last_jumped_turn: Option<usize>,

    // Keybindings & Appearance
    keybindings: KeybindingStore,
    recording_keybinding: Option<KeybindingAction>,
    appearance: AppearanceStore,
    system_fonts: Vec<String>,
    open_font_picker: Option<FontTarget>,
    ui_font_input: Entity<TextInput>,
    code_font_input: Entity<TextInput>,
    terminal_font_input: Entity<TextInput>,

    // Bottom PTY Terminal (⌘J)
    terminal_open: bool,
    terminal_height_px: f32,
    terminals: Vec<Entity<TerminalView>>,
    active_terminal_idx: usize,

    // Right Side Panel (Browser, Changes, Activity) & Responsive Workspace Context Card
    side_panel_open: bool,
    side_panel_tab: SidePanelTab,
    side_panel_width_px: f32,
    side_panel_custom_width: Option<f32>,
    side_panel_resizing: bool,
    side_browser: Option<SideBrowser>,
    browser_url_input: Entity<TextInput>,
    browser_state: BrowserNavState,
    browser_requested_url: Option<String>,
    browser_last_synced_url: Option<String>,
    browser_error: Option<String>,
    hovered_link: Option<String>,
    url_title_cache: HashMap<String, String>,
    git_branch: Option<String>,
    git_changes: Vec<GitChangedFile>,
    selected_diff_file: Option<String>,
    selected_diff_text: String,
    loading_git_changes: bool,
    loading_git_diff: bool,
    window_width_px: f32,
    window_height_px: f32,
    workspace_card_pinned: bool,
    workspace_card_popover_open: bool,
    workspace_scripts_expanded: bool,
    workspace_info: WorkspaceInfo,

    // Unified Execution Dock (Plan + Subagents, docked directly above composer)
    execution_dock_tab: Option<ExecutionDockTab>,
    execution_dock_plan_all_completed: bool,
    execution_dock_scroll: ScrollHandle,
    subagent_events_thread: Option<ThreadId>,
    subagent_last_status: Option<SubagentRunStatus>,
    subagent_events: Vec<ThreadEvent>,
    loading_subagent_events: bool,
    last_subagent_poll_at: Option<Instant>,

    // Composer autocomplete (@ files, $ skills, / commands)
    composer_trigger: Option<ActiveTrigger>,
    composer_candidates: Vec<CompletionCandidate>,
    composer_selected_idx: usize,
    composer_ac_scroll: ScrollHandle,
    project_files_cache: Vec<String>,
    project_files_root: Option<PathBuf>,
    skills_cache: Vec<SkillEntry>,

    auto_start_attempted: bool,
    llm_synced_once: bool,
    toast: Option<(SharedString, bool)>,
}

impl Drop for DiveApp {
    fn drop(&mut self) {
        self.ssh_tunnels.close_all();
        if let Some(mut child) = self.managed_daemon.take() {
            let _ = child.kill();
        }
    }
}

impl Focusable for DiveApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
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
            TextInput::new(
                "Ask anything. @ files or sessions, $ skills, / commands",
                cx,
            )
            .borderless()
            .multiline(10)
            .allow_empty_submit()
        });
        let sidebar_search_input = cx.new(|cx| {
            TextInput::new("Search", cx)
                .borderless()
                .compact()
                .allow_empty_submit()
        });
        let model_search_input = cx.new(|cx| {
            TextInput::new("Search models...", cx)
                .borderless()
                .compact()
                .allow_empty_submit()
        });
        let new_session_search_input = cx.new(|cx| {
            TextInput::new("Search...", cx)
                .borderless()
                .compact()
                .allow_empty_submit()
        });
        let rename_input = cx.new(|cx| TextInput::new("Enter session title...", cx));
        let peer_input = cx.new(|cx| TextInput::new("Paste peer WhaleId (64-char hex)...", cx));
        let provider_name_input =
            cx.new(|cx| TextInput::new("e.g. DeepSeek, Local vLLM, OpenRouter", cx));
        let api_key_input =
            cx.new(|cx| TextInput::new("sk-... (leave blank to keep saved key)", cx));
        let base_url_input = cx.new(|cx| {
            let mut i = TextInput::new("https://api.deepseek.com/v1", cx);
            i.set_text("https://api.deepseek.com/v1", window, cx);
            i
        });
        let fetch_models_search_input = cx.new(|cx| {
            TextInput::new("Search models...", cx)
                .borderless()
                .compact()
                .allow_empty_submit()
        });
        let context_window_input = cx.new(|cx| TextInput::new("Auto (e.g. 1M, 200k, 1048576)", cx));
        let max_output_tokens_input = cx.new(|cx| TextInput::new("Auto (e.g. 65536, 16k)", cx));
        let acp_command_input =
            cx.new(|cx| TextInput::new("e.g. opencode, agy, pi-acp, codex-acp, claude-code-acp", cx));
        let acp_args_input =
            cx.new(|cx| TextInput::new("Optional args (e.g. acp or -y @agentclientprotocol/codex-acp)", cx));
        let env_pair_uri_input = cx.new(|cx| {
            TextInput::new("dive-env://… or host:7420", cx).compact()
        });
        let ssh_target_input = cx.new(|cx| {
            TextInput::new(
                "user@host or ~/.ssh/config alias (e.g. ubuntu@gpu-box)",
                cx,
            )
            .compact()
        });
        let ssh_port_input = cx.new(|cx| {
            TextInput::new("7420", cx)
                .compact()
                .allow_empty_submit()
        });
        let ssh_key_input = cx.new(|cx| {
            TextInput::new("Optional SSH key (e.g. ~/.ssh/id_ed25519)", cx)
                .compact()
                .allow_empty_submit()
        });
        let env_name_input =
            cx.new(|cx| TextInput::new("Optional server name (defaults to remote hostname)", cx).compact().allow_empty_submit());
        let env_token_input = cx.new(|cx| {
            TextInput::new(
                "Remote auth token (leave blank to keep existing when editing)",
                cx,
            )
            .compact()
        });
        let env_route_label_input =
            cx.new(|cx| TextInput::new("Route label (e.g. LAN, Tailscale, Public, SSH)", cx).compact());
        let env_route_addr_input = cx.new(|cx| {
            TextInput::new(RouteKindChoice::Tcp.address_placeholder(), cx).compact()
        });
        let env_route_extra_input = cx.new(|cx| {
            TextInput::new("Optional remote port (7420) or Island URLs", cx)
                .compact()
                .allow_empty_submit()
        });
        let remote_project_path_input = cx.new(|cx| {
            TextInput::new("Remote directory path (e.g. ~/projects/app or /srv/repo)", cx).compact()
        });
        let browser_url_input = cx.new(|cx| {
            TextInput::new("Enter URL or click a link...", cx)
                .borderless()
                .compact()
        });

        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _, ev: &InputSubmitEvent, w, cx| {
                this.handle_prompt_submit(ev.text.clone(), w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _, ev: &InputChangedEvent, _, cx| {
                this.update_composer_autocomplete(&ev.text, ev.cursor, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _, ev: &InputNavEvent, w, cx| {
                this.handle_composer_nav(ev.key, w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &prompt_input,
            window,
            |this, _, ev: &InputPasteImageEvent, _, cx| {
                this.handle_pasted_images(ev.images.clone(), ev.paths.clone(), cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, _, ev: &InputChangedEvent, _, cx| {
                this.sidebar_search_query = ev.text.clone();
                cx.notify();
            },
        )
        .detach();
        cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, _, ev: &InputSubmitEvent, w, cx| {
                let q = ev.text.trim().to_ascii_lowercase();
                let hit = this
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
                    .map(|t| t.id);
                if let Some(tid) = hit {
                    this.select_thread(tid, cx);
                    this.focus_prompt(w, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &rename_input,
            window,
            |this, _, ev: &InputSubmitEvent, w, cx| {
                this.commit_rename(ev.text.clone(), w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &model_search_input,
            window,
            |this, _, ev: &InputChangedEvent, _, cx| {
                this.model_search_query = ev.text.clone();
                this.model_picker_idx = 0;
                cx.notify();
            },
        )
        .detach();
        cx.subscribe_in(
            &fetch_models_search_input,
            window,
            |this, _, ev: &InputChangedEvent, _, cx| {
                this.fetch_models_search_query = ev.text.clone();
                cx.notify();
            },
        )
        .detach();
        for prov_input in [
            &provider_name_input,
            &base_url_input,
            &api_key_input,
            &context_window_input,
            &max_output_tokens_input,
            &acp_command_input,
            &acp_args_input,
        ] {
            cx.subscribe(prov_input, |this, _, _: &InputChangedEvent, cx| {
                this.schedule_provider_autosave(cx);
            })
            .detach();
            cx.subscribe(prov_input, |this, _, _: &InputSubmitEvent, cx| {
                this.commit_provider_edit_now(cx);
            })
            .detach();
        }
        cx.subscribe_in(
            &model_search_input,
            window,
            |this, _, ev: &InputNavEvent, _, cx| {
                this.handle_model_picker_nav(ev.key, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &model_search_input,
            window,
            |this, _, _ev: &InputSubmitEvent, w, cx| {
                this.accept_model_picker_selection(w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &new_session_search_input,
            window,
            |this, _, ev: &InputChangedEvent, _, cx| {
                this.new_session_search_query = ev.text.clone();
                this.new_session_picker_idx = 0;
                cx.notify();
            },
        )
        .detach();
        cx.subscribe_in(
            &new_session_search_input,
            window,
            |this, _, ev: &InputNavEvent, _, cx| {
                this.handle_new_session_nav(ev.key, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &new_session_search_input,
            window,
            |this, _, _ev: &InputSubmitEvent, w, cx| {
                this.accept_new_session_selection(w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &browser_url_input,
            window,
            |this, _, ev: &InputSubmitEvent, w, cx| {
                this.navigate_side_browser(&ev.text, w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &env_pair_uri_input,
            window,
            |this, _, _ev: &InputSubmitEvent, w, cx| {
                this.import_pairing_uri_from_input(w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &ssh_target_input,
            window,
            |this, _, _ev: &InputSubmitEvent, w, cx| {
                this.start_ssh_auto_setup_from_form(w, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &remote_project_path_input,
            window,
            |this, _, ev: &InputSubmitEvent, w, cx| {
                this.submit_remote_project_path(ev.text.clone(), w, cx);
            },
        )
        .detach();

        let appearance = AppearanceStore::load_default();
        let system_fonts = Vec::new();

        let make_font_input = |target: FontTarget, window: &mut Window, cx: &mut Context<Self>| {
            let initial = appearance.font_value(target).to_string();
            let input = cx.new(|cx| {
                let mut i = TextInput::new(target.default_label(), cx)
                    .compact()
                    .allow_empty_submit();
                if !initial.is_empty() {
                    i.set_text(initial, window, cx);
                }
                i
            });
            cx.subscribe_in(
                &input,
                window,
                move |this, _, _ev: &InputChangedEvent, _, cx| {
                    this.open_font_picker = Some(target);
                    cx.notify();
                },
            )
            .detach();
            cx.subscribe_in(
                &input,
                window,
                move |this, _, ev: &InputSubmitEvent, w, cx| {
                    this.apply_font_choice(target, ev.text.clone(), w, cx);
                },
            )
            .detach();
            input
        };
        let ui_font_input = make_font_input(FontTarget::Ui, window, cx);
        let code_font_input = make_font_input(FontTarget::Code, window, cx);
        let terminal_font_input = make_font_input(FontTarget::Terminal, window, cx);
        let worktree_branch_input = cx.new(|cx| {
            TextInput::new("Branch name (optional, e.g. feat/my-fix)", cx)
                .compact()
                .allow_empty_submit()
        });
        cx.subscribe_in(
            &worktree_branch_input,
            window,
            |_this, _, _ev: &InputChangedEvent, _, cx| {
                cx.notify();
            },
        )
        .detach();
        cx.subscribe_in(
            &worktree_branch_input,
            window,
            |this, _, _ev: &InputSubmitEvent, w, cx| {
                this.composer_popover = None;
                this.popover_opened_at = None;
                this.focus_prompt(w, cx);
                cx.notify();
            },
        )
        .detach();

        let env_store = EnvironmentStore::load(ipc.data_dir());
        let active_env_id = env_store.active_env_id.clone();
        let mut env_states = HashMap::new();
        for env in &env_store.environments {
            env_states.insert(env.id.clone(), EnvironmentLiveState::default());
        }
        let ssh_tunnels = Arc::new(SshTunnelManager::new());

        let mut app = Self {
            focus_handle: cx.focus_handle(),
            ipc,
            managed_daemon: None,
            ssh_tunnels,
            env_store,
            env_states,
            thread_envs: HashMap::new(),
            active_env_id: active_env_id.clone(),
            settings_target_env_id: active_env_id.clone(),
            selected_env_in_settings: active_env_id,
            connect_server_mode: ConnectServerMode::SshAutoSetup,
            env_dialog_open: false,
            adding_route_for_env_id: None,
            expanded_env_routes: HashSet::new(),
            env_row_menu: None,
            ssh_setup_force_reinstall: false,
            ssh_setup_running: false,
            ssh_setup_progress: None,
            ssh_setup_error: None,
            editing_remote_env_id: None,
            adding_route_kind: RouteKindChoice::Tcp,
            probing_env_routes: HashSet::new(),
            syncing_envs: HashSet::new(),
            remote_project_modal_open: false,
            remote_project_target_env_id: None,
            bg_env_sync_tick: 0,
            settings_open: None,
            sidebar_open: true,
            sidebar_width_px: SIDEBAR_FULL_WIDTH,
            sidebar_anim: None,
            sidebar_view_mode: SidebarViewMode::Settled,
            collapsed_projects: HashSet::new(),
            working_section_collapsed: false,
            snoozed_section_collapsed: true,
            settled_section_collapsed: true,
            settled_visible_limit: 10,
            unread_threads: HashSet::new(),
            sidebar_motion: SidebarMotion::default(),
            thread_menu: None,
            snooze_menu: None,
            snooze_menu_opened_at: None,
            composer_popover: None,
            draft_worktree_target: DraftWorktreeTarget::Local,
            worktree_branch_input,
            worktrees_snapshot: None,
            worktrees_snapshot_root: None,
            loading_worktrees: false,
            workspace_worktrees_expanded: false,
            model_search_input,
            model_search_query: String::new(),
            model_picker_tab: ModelPickerTab::All,
            model_picker_idx: 0,
            effort_slider_bounds: Arc::new(Mutex::new(None)),
            effort_slider_dragging: false,
            project_menu_open: false,
            new_session_modal_open: false,
            new_session_opened_at: None,
            new_session_search_input,
            new_session_search_query: String::new(),
            new_session_picker_idx: 0,
            new_session_scroll: ScrollHandle::new(),
            renaming_thread: None,
            generating_titles: HashSet::new(),
            message_style: MessageStyle::Subtle,
            expand_reasoning_by_default: false,
            expanded_items: HashSet::new(),
            expanded_full_items: HashSet::new(),
            scroll_handle: ScrollHandle::new(),
            auto_scroll_pinned: true,
            pending_scroll_to_bottom: false,
            last_user_scroll_at: None,
            text_selection: TextSelection::new(),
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
            editing_provider_has_key: false,
            expanded_provider_id: None,
            provider_add_open: false,
            provider_add_mode: ProviderAddMode::Preset,
            provider_preset_selected: false,
            provider_preset_filter: ProviderPresetFilter::All,
            fetching_provider_models: false,
            fetch_models_modal_open: false,
            fetch_models_candidates: Vec::new(),
            fetch_models_picked: HashSet::new(),
            fetch_models_search_query: String::new(),
            fetch_models_import_protocol: None,
            fetch_models_error: None,
            open_model_protocol_row: None,
            pending_focus_fetch_search: false,
            pending_focus_remote_project: false,
            provider_autosave_seq: 0,
            provider_autosave_dirty: false,
            provider_autosave_state: ProviderAutosaveState::Idle,
            active_streams: HashMap::new(),
            stream_cancels: HashMap::new(),
            pending_draft_stream_id: None,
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
            provider_model_inputs: Vec::new(),
            fetch_models_search_input,
            context_window_input,
            max_output_tokens_input,
            acp_command_input,
            acp_args_input,
            env_pair_uri_input,
            ssh_target_input,
            ssh_port_input,
            ssh_key_input,
            env_name_input,
            env_token_input,
            env_route_label_input,
            env_route_addr_input,
            env_route_extra_input,
            remote_project_path_input,
            pending_images: Vec::new(),
            pending_files: Vec::new(),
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
            appearance,
            system_fonts,
            open_font_picker: None,
            ui_font_input,
            code_font_input,
            terminal_font_input,
            terminal_open: false,
            terminal_height_px: 260.0,
            terminals: Vec::new(),
            active_terminal_idx: 0,
            side_panel_open: false,
            side_panel_tab: SidePanelTab::Changes,
            side_panel_width_px: 360.0,
            side_panel_custom_width: None,
            side_panel_resizing: false,
            side_browser: None,
            browser_url_input,
            browser_state: BrowserNavState::default(),
            browser_requested_url: None,
            browser_last_synced_url: None,
            browser_error: None,
            hovered_link: None,
            url_title_cache: HashMap::new(),
            git_branch: None,
            git_changes: Vec::new(),
            selected_diff_file: None,
            selected_diff_text: String::new(),
            loading_git_changes: false,
            loading_git_diff: false,
            window_width_px: 1200.0,
            window_height_px: 800.0,
            workspace_card_pinned: true,
            workspace_card_popover_open: false,
            workspace_scripts_expanded: false,
            workspace_info: WorkspaceInfo::initial(),
            execution_dock_tab: None,
            execution_dock_plan_all_completed: false,
            execution_dock_scroll: ScrollHandle::new(),
            subagent_events_thread: None,
            subagent_last_status: None,
            subagent_events: Vec::new(),
            loading_subagent_events: false,
            last_subagent_poll_at: None,
            composer_trigger: None,
            composer_candidates: Vec::new(),
            composer_selected_idx: 0,
            composer_ac_scroll: ScrollHandle::new(),
            project_files_cache: Vec::new(),
            project_files_root: None,
            skills_cache: discover_skills(None),
            auto_start_attempted: false,
            llm_synced_once: false,
            toast: None,
        };
        app.sync_appearance(cx);
        app.ensure_anim_loop(cx);
        app.start_sync_loop(cx);
        // Kick off local daemon immediately if not already listening so Local sessions appear ASAP,
        // in parallel with all remote servers.
        if !app.ipc.is_socket_ready() {
            app.auto_start_attempted = true;
            app.start_local_daemon(cx);
        }
        app.refresh_from_daemon(cx);
        app.sync_all_other_environments(cx);
        app.refresh_workspace_info(cx);
        cx.spawn(async move |this, cx| {
            let host = cx
                .background_executor()
                .spawn(async { WorkspaceInfo::resolve_host_name() })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.workspace_info.host_name = host;
                cx.notify();
            });
        })
        .detach();
        app
    }

    pub(super) fn theme(&self) -> ThemePalette {
        self.appearance.palette()
    }
}

impl Render for DiveApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(px(self.appearance.ui_rem_px()));
        let theme = self.theme();
        let ui_font = SharedString::from(self.appearance.ui_font().to_string());
        let vp = window.viewport_size();
        let (vp_w, vp_h): (f32, f32) = (vp.width.into(), vp.height.into());
        if (vp_w - self.window_width_px).abs() > 0.5 || (vp_h - self.window_height_px).abs() > 0.5 {
            self.window_width_px = vp_w;
            self.window_height_px = vp_h;
            if self.workspace_card_can_dock() && self.workspace_card_popover_open {
                self.workspace_card_popover_open = false;
            }
        }
        self.sync_side_browser_state(window, cx);
        self.ensure_window_focus(window, cx);
        let bg_opacity = if self.settings_open.is_some() {
            1.0 - 0.55 * anim_progress(self.modal_opened_at, 150.0)
        } else if self.new_session_modal_open {
            1.0 - 0.45 * anim_progress(self.new_session_opened_at, 120.0)
        } else {
            1.0
        };
        let sidebar = (self.sidebar_width_px > 0.5).then(|| self.render_sidebar(cx));

        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .font_family(ui_font)
            .bg(rgb(theme.canvas))
            .text_color(rgb(theme.text))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if !this.side_panel_resizing {
                    return;
                }
                if ev.pressed_button == Some(MouseButton::Left) {
                    let mouse_x: f32 = ev.position.x.into();
                    let max_w = (this.window_width_px - this.sidebar_width_px - 380.0).max(320.0);
                    let next_w = (this.window_width_px - mouse_x).clamp(300.0, max_w);
                    this.side_panel_width_px = next_w;
                    this.side_panel_custom_width = Some(next_w);
                    cx.notify();
                } else {
                    this.side_panel_resizing = false;
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if this.side_panel_resizing {
                        this.side_panel_resizing = false;
                        cx.notify();
                    }
                }),
            )
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.attach_image_paths(paths.0.iter().cloned().collect(), cx);
            }))
            .on_action(cx.listener(Self::on_new_thread))
            .on_action(cx.listener(Self::on_new_no_project_thread))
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
            .on_action(cx.listener(Self::on_copy_selection))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .size_full()
                    .overflow_hidden()
                    .opacity(bg_opacity)
                    .when_some(sidebar, |el, sb| el.child(sb))
                    .child(self.render_workspace_view(cx))
                    .when(self.side_panel_open, |el| {
                        el.child(self.render_right_side_panel(cx))
                    }),
            )
            .when(self.project_menu_open, |el| {
                el.child(self.render_project_menu_overlay(cx))
            })
            .when(
                self.workspace_card_popover_open && !self.workspace_card_can_dock(),
                |el| el.child(self.render_workspace_card_popover_overlay(cx)),
            )
            .when_some(self.thread_menu, |el, (tid, x, y)| {
                el.child(self.render_thread_menu_overlay(tid, x, y, cx))
            })
            .when_some(self.snooze_menu, |el, (tid, x, y)| {
                el.child(self.render_snooze_menu_overlay(tid, x, y, cx))
            })
            .when_some(self.composer_trigger.clone(), |el, trigger| {
                el.child(self.render_composer_autocomplete_overlay(&trigger, cx))
            })
            .when_some(self.composer_popover, |el, pop| {
                el.child(self.render_composer_popover_overlay(pop, cx))
            })
            .when(self.new_session_modal_open, |el| {
                el.child(self.render_new_session_modal(cx))
            })
            .when_some(self.settings_open, |el, tab| {
                el.child(self.render_settings_modal(tab, cx))
            })
            .when(self.remote_project_modal_open, |el| {
                el.child(self.render_remote_project_modal(cx))
            })
            .when_some(self.lightbox_image.clone(), |el, (image, filename)| {
                el.child(self.render_lightbox_overlay(image, filename, cx))
            })
    }
}

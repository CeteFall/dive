use super::helpers::*;
use super::*;
use crate::appearance::{FontTarget, ThemeMode, ThemePreset, collect_system_fonts};
use crate::composer_triggers::{
    SessionCandidateInput, SlashCommand, TriggerKind, build_candidates, collect_project_files,
    discover_skills, expand_skills_in_prompt, parse_active_trigger_at,
};
use crate::ipc_client::StreamCallOutcome;
use crate::keybindings::{KeybindingAction, format_keystroke_display, keystroke_from_key_down};
use crate::text_input::InputNavKey;
use chrono::Utc;
use dive_proto::{
    ApprovalDecision, LocalIpcRequest, LocalIpcResponse, ProjectEntry, ProviderPreset,
    ProviderProfile, ProviderProtocol, ReasoningEffort, RolePreset, SandboxMode, ThreadEvent,
    ThreadId, ThreadSummary, TurnId, TurnStreamChunk, WhaleId, find_provider_preset,
};
use gpui::{
    ClipboardItem, Context, Focusable, Image, KeyDownEvent, PathPromptOptions, SharedString, Window,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

impl DiveApp {
    /// Spawn a background IPC request against the active workspace environment and deliver
    /// the response to `on_done` on the UI thread.
    pub(super) fn spawn_ipc<F>(&self, req: LocalIpcRequest, on_done: F, cx: &mut Context<Self>)
    where
        F: FnOnce(&mut Self, Result<LocalIpcResponse, String>, &mut Context<Self>) + 'static,
    {
        self.spawn_env_ipc(self.active_env_id.clone(), req, on_done, cx);
    }

    /// Spawn a runtime-settings IPC mutation against the active workspace environment and apply
    /// the returned `RuntimeSettings` snapshot.
    pub(super) fn spawn_runtime_ipc(
        &self,
        req: LocalIpcRequest,
        toast_msg: Option<String>,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        self.spawn_env_runtime_ipc(
            self.active_env_id.clone(),
            req,
            toast_msg,
            close_popover,
            cx,
        );
    }

    pub fn focus_prompt(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.text_selection.clear();
        window.focus(&self.prompt_input.focus_handle(cx), cx);
    }

    pub(super) fn on_new_thread(&mut self, _: &NewThread, w: &mut Window, cx: &mut Context<Self>) {
        if self.new_session_modal_open {
            self.close_new_session_modal(w, cx);
        } else {
            self.open_new_session_modal(w, cx);
        }
    }

    pub(super) fn on_new_no_project_thread(
        &mut self,
        _: &NewNoProjectThread,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_new_session_no_project(w, cx);
    }

    pub(super) fn open_new_session_modal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.composer_popover = None;
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        self.workspace_card_popover_open = false;
        self.new_session_modal_open = true;
        self.new_session_opened_at = Some(Instant::now());
        self.new_session_search_query.clear();
        self.new_session_picker_idx = 0;
        self.new_session_search_input
            .update(cx, |input, cx| input.clear(w, cx));
        w.focus(&self.new_session_search_input.focus_handle(cx), cx);
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn close_new_session_modal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.new_session_modal_open {
            return;
        }
        self.new_session_modal_open = false;
        self.new_session_opened_at = None;
        self.new_session_search_query.clear();
        self.new_session_picker_idx = 0;
        self.new_session_search_input
            .update(cx, |input, cx| input.clear(w, cx));
        self.focus_prompt(w, cx);
        cx.notify();
    }

    /// Collect `(env_id, env_label, is_remote, projects)` across all enabled/connected environments.
    pub(super) fn all_environment_projects(&self) -> Vec<(String, String, bool, ProjectEntry)> {
        let mut out = Vec::new();
        for env in &self.env_store.environments {
            if !env.is_local && !env.auto_connect {
                continue;
            }
            let projects = if env.id == self.active_env_id {
                self.runtime_settings.projects.clone()
            } else {
                self.env_states
                    .get(&env.id)
                    .and_then(|s| s.runtime_settings.as_ref())
                    .map(|rt| rt.projects.clone())
                    .unwrap_or_default()
            };
            let label = if env.is_local {
                "Local".to_string()
            } else {
                env.name.clone()
            };
            for p in projects {
                out.push((env.id.clone(), label.clone(), !env.is_local, p));
            }
        }
        out
    }

    pub(super) fn build_new_session_items(&self) -> Vec<NewSessionItem> {
        let active_env_id = self.active_env_id.as_str();
        let active_proj_id = self.runtime_settings.active_project_id.as_deref();
        let q = self.new_session_search_query.trim().to_ascii_lowercase();

        // Collect projects across all connected environments, preserving pin/MRU ordering.
        let mut all_ordered: Vec<(String, String, bool, ProjectEntry, bool)> = Vec::new();
        for env in &self.env_store.environments {
            if !env.is_local && !env.auto_connect {
                continue;
            }
            let rt_opt = if env.id == active_env_id {
                Some(&self.runtime_settings)
            } else {
                self.env_states
                    .get(&env.id)
                    .and_then(|s| s.runtime_settings.as_ref())
            };
            let Some(rt) = rt_opt else {
                continue;
            };
            let cur_id = (env.id == active_env_id)
                .then_some(active_proj_id)
                .flatten();
            let env_label = if env.is_local {
                "Local".to_string()
            } else {
                env.name.clone()
            };
            for (proj, pinned) in self.appearance.ordered_projects(&rt.projects, cur_id) {
                all_ordered.push((
                    env.id.clone(),
                    env_label.clone(),
                    !env.is_local,
                    proj.clone(),
                    pinned,
                ));
            }
        }
        // Keep pinned projects first across all environments.
        all_ordered.sort_by_key(|(_, _, _, _, pinned)| !*pinned);

        let local_no_project = NewSessionItem::NoProject {
            env_id: LOCAL_ENVIRONMENT_ID.to_string(),
            env_label: "Local".to_string(),
            is_remote: false,
            is_current: active_env_id == LOCAL_ENVIRONMENT_ID && active_proj_id.is_none(),
        };

        let remote_envs: Vec<(String, String)> = self
            .env_store
            .environments
            .iter()
            .filter(|e| !e.is_local && e.auto_connect)
            .filter(|e| {
                self.env_states
                    .get(&e.id)
                    .is_some_and(|s| s.status.is_connected())
                    || (e.id == active_env_id && self.daemon_online)
            })
            .map(|e| (e.id.clone(), e.name.clone()))
            .collect();

        if q.is_empty() {
            let pinned_count = all_ordered.iter().filter(|(_, _, _, _, p)| *p).count();
            let no_proj_slot = if all_ordered.is_empty() {
                0
            } else if pinned_count > 0 {
                pinned_count
            } else {
                1
            };

            let mut items = Vec::with_capacity(all_ordered.len() + remote_envs.len() + 3);
            for (idx, (env_id, env_label, _is_remote, proj, pinned)) in
                all_ordered.into_iter().enumerate()
            {
                if idx == no_proj_slot {
                    items.push(local_no_project.clone());
                }
                let is_current =
                    env_id == active_env_id && active_proj_id == Some(proj.id.as_str());
                items.push(NewSessionItem::Project {
                    env_id,
                    env_label,
                    project: proj,
                    pinned,
                    is_current,
                    shortcut_digit: (idx < 9).then_some((idx + 1) as u8),
                });
            }
            if no_proj_slot >= items.len() {
                items.push(local_no_project);
            }
            for (rid, rname) in &remote_envs {
                items.push(NewSessionItem::NoProject {
                    env_id: rid.clone(),
                    env_label: rname.clone(),
                    is_remote: true,
                    is_current: active_env_id == rid && active_proj_id.is_none(),
                });
            }
            items.push(NewSessionItem::AddFolder {
                env_id: LOCAL_ENVIRONMENT_ID.to_string(),
                env_label: "Local".to_string(),
                is_remote: false,
            });
            for (rid, rname) in remote_envs {
                items.push(NewSessionItem::AddFolder {
                    env_id: rid,
                    env_label: rname,
                    is_remote: true,
                });
            }
            return items;
        }

        let mut items = Vec::new();
        for (idx, (env_id, env_label, _is_remote, proj, pinned)) in
            all_ordered.into_iter().enumerate()
        {
            if proj.name.to_ascii_lowercase().contains(&q)
                || proj.path.to_ascii_lowercase().contains(&q)
                || env_label.to_ascii_lowercase().contains(&q)
            {
                let is_current =
                    env_id == active_env_id && active_proj_id == Some(proj.id.as_str());
                items.push(NewSessionItem::Project {
                    env_id,
                    env_label,
                    project: proj,
                    pinned,
                    is_current,
                    shortcut_digit: (idx < 9).then_some((idx + 1) as u8),
                });
            }
        }
        if "no project".contains(&q) || "scratch".contains(&q) || "local".contains(&q) {
            items.push(local_no_project);
        }
        for (rid, rname) in &remote_envs {
            if "no project".contains(&q)
                || "scratch".contains(&q)
                || rname.to_ascii_lowercase().contains(&q)
            {
                items.push(NewSessionItem::NoProject {
                    env_id: rid.clone(),
                    env_label: rname.clone(),
                    is_remote: true,
                    is_current: active_env_id == rid && active_proj_id.is_none(),
                });
            }
        }
        if "add project folder".contains(&q) || items.is_empty() {
            items.push(NewSessionItem::AddFolder {
                env_id: LOCAL_ENVIRONMENT_ID.to_string(),
                env_label: "Local".to_string(),
                is_remote: false,
            });
            for (rid, rname) in remote_envs {
                items.push(NewSessionItem::AddFolder {
                    env_id: rid,
                    env_label: rname,
                    is_remote: true,
                });
            }
        }
        items
    }

    pub(super) fn handle_new_session_nav(&mut self, key: InputNavKey, cx: &mut Context<Self>) {
        if !self.new_session_modal_open {
            return;
        }
        let len = self.build_new_session_items().len();
        if len == 0 {
            return;
        }
        match key {
            InputNavKey::Up => {
                self.new_session_picker_idx = if self.new_session_picker_idx == 0 {
                    len - 1
                } else {
                    self.new_session_picker_idx - 1
                };
            }
            InputNavKey::Down | InputNavKey::Tab => {
                self.new_session_picker_idx = (self.new_session_picker_idx + 1) % len;
            }
        }
        self.new_session_scroll
            .scroll_to_item(self.new_session_picker_idx);
        cx.notify();
    }

    pub(super) fn accept_new_session_selection(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.new_session_modal_open {
            return;
        }
        let items = self.build_new_session_items();
        let Some(item) = items
            .get(self.new_session_picker_idx)
            .or_else(|| items.first())
            .cloned()
        else {
            self.close_new_session_modal(w, cx);
            return;
        };
        match item {
            NewSessionItem::Project {
                env_id, project, ..
            } => {
                self.start_new_session_in_project_on(env_id, project.id, w, cx);
            }
            NewSessionItem::NoProject { env_id, .. } => {
                self.start_new_session_no_project_on(env_id, w, cx);
            }
            NewSessionItem::AddFolder {
                env_id, is_remote, ..
            } => {
                self.close_new_session_modal(w, cx);
                if is_remote {
                    self.open_remote_project_modal(env_id, cx);
                } else {
                    self.switch_workspace_env_context(LOCAL_ENVIRONMENT_ID.to_string(), cx);
                    self.open_add_project_picker(cx);
                }
            }
        }
    }

    pub(super) fn start_new_session_in_project_on(
        &mut self,
        env_id: String,
        project_id: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_new_session_modal(w, cx);
        self.switch_workspace_env_context(env_id, cx);
        self.appearance
            .touch_project_used(&project_id, Utc::now().timestamp_millis());
        if self.runtime_settings.active_project_id.as_deref() == Some(project_id.as_str()) {
            self.create_new_thread(cx);
        } else {
            self.select_project(Some(project_id), cx);
        }
        self.focus_prompt(w, cx);
    }

    pub(super) fn start_new_session_no_project_on(
        &mut self,
        env_id: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_new_session_modal(w, cx);
        self.switch_workspace_env_context(env_id, cx);
        if self.runtime_settings.active_project_id.is_none() {
            self.create_new_thread(cx);
        } else {
            self.select_project(None, cx);
        }
        self.focus_prompt(w, cx);
    }

    pub(super) fn start_new_session_no_project(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.start_new_session_no_project_on(self.active_env_id.clone(), w, cx);
    }

    pub(super) fn select_new_session_project_slot(
        &mut self,
        slot_idx: usize,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let items = self.build_new_session_items();
        let proj_items: Vec<(String, String)> = items
            .into_iter()
            .filter_map(|item| match item {
                NewSessionItem::Project {
                    env_id, project, ..
                } => Some((env_id, project.id)),
                _ => None,
            })
            .collect();
        let Some((env_id, pid)) = proj_items.get(slot_idx).cloned() else {
            return false;
        };
        self.start_new_session_in_project_on(env_id, pid, w, cx);
        true
    }

    pub(super) fn toggle_pin_project_in_modal(&mut self, project_id: &str, cx: &mut Context<Self>) {
        self.appearance.toggle_project_pin(project_id);
        let items = self.build_new_session_items();
        if let Some(pos) = items.iter().position(|item| match item {
            NewSessionItem::Project { project, .. } => project.id == project_id,
            _ => false,
        }) {
            self.new_session_picker_idx = pos;
        } else if !items.is_empty() {
            self.new_session_picker_idx = self.new_session_picker_idx.min(items.len() - 1);
        }
        cx.notify();
    }

    pub(super) fn focus_session_search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.sidebar_open {
            self.set_sidebar_open(true, cx);
        }
        w.focus(&self.sidebar_search_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn clear_sidebar_search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_search_query.clear();
        self.sidebar_search_input
            .update(cx, |input, cx| input.clear(w, cx));
        cx.notify();
    }

    pub(super) fn on_focus_session_search(
        &mut self,
        _: &FocusSessionSearch,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_session_search(w, cx);
    }

    pub(super) fn set_settings_open(&mut self, tab: Option<SettingsTab>, cx: &mut Context<Self>) {
        let was_open = self.settings_open.is_some();
        self.settings_open = tab;
        if tab == Some(SettingsTab::Appearance) && self.system_fonts.is_empty() {
            self.system_fonts = collect_system_fonts(cx.text_system().all_font_names());
        }
        if tab != Some(SettingsTab::Keybindings) {
            self.recording_keybinding = None;
        }
        if tab != Some(SettingsTab::Appearance) {
            self.open_font_picker = None;
        }
        self.env_row_menu = None;
        if tab != Some(SettingsTab::Environments) {
            self.env_dialog_open = false;
            self.adding_route_for_env_id = None;
            self.editing_remote_env_id = None;
        }
        if tab != Some(SettingsTab::Providers) {
            self.collapse_provider_editors(cx);
        }
        if tab.is_some() && !was_open {
            self.modal_opened_at = Some(Instant::now());
            self.settings_target_env_id = self.active_env_id.clone();
            self.selected_env_in_settings = self.active_env_id.clone();
            if let Some(active) = self.settings_target_active_provider() {
                self.load_provider_into_form_silent(&active, cx);
            }
            self.sync_all_other_environments(cx);
            self.ensure_anim_loop(cx);
        } else if tab.is_none() {
            self.modal_opened_at = None;
        }
        cx.notify();
    }

    pub(super) fn set_sidebar_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sidebar_open == open {
            return;
        }
        self.sidebar_open = open;
        let target = if open { SIDEBAR_FULL_WIDTH } else { 0.0 };
        self.sidebar_anim = Some((self.sidebar_width_px, target, Instant::now()));
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn show_toast(
        &mut self,
        msg: impl Into<SharedString>,
        is_err: bool,
        cx: &mut Context<Self>,
    ) {
        self.toast = Some((msg.into(), is_err));
        self.toast_shown_at = Some(Instant::now());
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn start_title_animation(
        &mut self,
        thread_id: ThreadId,
        old_title: &str,
        new_title: &str,
        cx: &mut Context<Self>,
    ) {
        if old_title != new_title && !new_title.trim().is_empty() {
            self.title_anims
                .insert(thread_id, TitleRewriteAnim::new(old_title, new_title));
            self.ensure_anim_loop(cx);
        }
    }

    pub(super) fn rendered_title(
        &self,
        thread_id: ThreadId,
        fallback: &str,
    ) -> (String, bool, bool) {
        self.title_anims.get(&thread_id).map_or_else(
            || (fallback.to_string(), false, false),
            TitleRewriteAnim::sample,
        )
    }

    fn has_fast_ui_animations(&self) -> bool {
        if !self.title_anims.is_empty()
            || !self.generating_titles.is_empty()
            || !self.probing_env_routes.is_empty()
            || self.ssh_setup_running
            || self.sidebar_anim.is_some()
            || self.sidebar_motion.has_active()
            || self.loading_thread.is_some()
            || self.fetching_provider_models
            || matches!(self.provider_autosave_state, ProviderAutosaveState::Saving)
            || self.loading_git_changes
            || self.loading_git_diff
            || self.copied_message.is_some()
            || !self.initial_sync_done
        {
            return true;
        }
        let recent = |t: Option<Instant>, ms: u64| {
            t.is_some_and(|x| x.elapsed() < Duration::from_millis(ms))
        };
        recent(self.modal_opened_at, 200)
            || recent(self.new_session_opened_at, 160)
            || recent(self.popover_opened_at, 160)
            || recent(self.project_menu_opened_at, 160)
            || recent(self.snooze_menu_opened_at, 160)
            || recent(self.menu_opened_at, 160)
            || matches!((&self.toast, self.toast_shown_at), (Some((_, is_err)), Some(t)) if !is_err || t.elapsed() < Duration::from_millis(180))
    }

    pub(super) fn active_stream_thread_id(&self) -> Option<ThreadId> {
        self.active_thread.or(self.pending_draft_stream_id)
    }

    pub(super) fn active_stream(&self) -> Option<&ActiveStreamState> {
        let tid = self.active_stream_thread_id()?;
        self.active_streams.get(&tid)
    }

    pub(super) fn active_stream_mut(&mut self) -> Option<&mut ActiveStreamState> {
        let tid = self.active_stream_thread_id()?;
        self.active_streams.get_mut(&tid)
    }

    pub(super) fn is_active_thread_running(&self) -> bool {
        self.active_stream_thread_id()
            .is_some_and(|tid| self.active_streams.contains_key(&tid))
    }

    pub(super) fn has_active_animations(&self) -> bool {
        !self.active_streams.is_empty()
            || self.has_fast_ui_animations()
            || (self.side_panel_open
                && self.side_panel_tab == SidePanelTab::Browser
                && self.side_browser.is_some())
    }

    pub(super) fn is_user_actively_scrolling(&self) -> bool {
        self.last_user_scroll_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(220))
    }

    pub(super) fn ensure_anim_loop(&mut self, cx: &mut Context<Self>) {
        if self.anim_loop_active {
            return;
        }
        self.anim_loop_active = true;
        cx.spawn(async move |this, cx| {
            let mut tick_idx: u64 = 0;
            loop {
                let fast = this
                    .read_with(cx, |app, _| {
                        app.has_fast_ui_animations()
                            || app
                                .active_streams
                                .values()
                                .any(|s| s.content_shown_chars == 0)
                    })
                    .unwrap_or(false);
                let interval_ms = if fast { 16 } else { 33 };
                cx.background_executor()
                    .timer(Duration::from_millis(interval_ms))
                    .await;
                tick_idx = tick_idx.wrapping_add(1);
                let keep = this.update(cx, |app, cx| {
                    let advanced = app.tick_animations(cx);
                    let active = app.has_active_animations();
                    if !active {
                        app.anim_loop_active = false;
                    }
                    // Repaint whenever text/state advanced, a fast UI transition is running,
                    // or on periodic ticks for subtle sidebar/working spinners.
                    let needs_repaint = advanced
                        || !active
                        || app.has_fast_ui_animations()
                        || app
                            .active_streams
                            .values()
                            .any(|s| s.content_shown_chars == 0 || tick_idx.is_multiple_of(3));
                    if needs_repaint {
                        cx.notify();
                    }
                    active
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn tick_animations(&mut self, cx: &mut Context<Self>) -> bool {
        let mut title_updates: Vec<ThreadSummary> = Vec::new();
        let mut title_gens: Vec<ThreadId> = Vec::new();
        let mut advanced = false;
        for stream in self.active_streams.values_mut() {
            let (chg, upd, generating) = stream.drain_and_advance();
            if chg {
                advanced = true;
            }
            if generating {
                title_gens.push(stream.thread_id);
            }
            if let Some(updated) = upd {
                title_updates.push(updated);
            }
        }
        for tid in title_gens {
            self.generating_titles.insert(tid);
        }
        for updated in title_updates {
            self.generating_titles.remove(&updated.id);
            self.replace_thread_summary_animated(updated, cx);
        }

        self.title_anims.retain(|_, a| !a.is_done());
        self.sidebar_motion.prune(Instant::now());

        if let Some((from, to, started)) = self.sidebar_anim {
            let p = ease_out_cubic((started.elapsed().as_secs_f32() * 1000.0) / 160.0);
            self.sidebar_width_px = if p >= 1.0 {
                self.sidebar_anim = None;
                to
            } else {
                from + (to - from) * p
            };
        }

        if matches!((&self.toast, self.toast_shown_at), (Some((_, false)), Some(t)) if t.elapsed() >= Duration::from_millis(3300))
        {
            self.toast = None;
            self.toast_shown_at = None;
        }
        if self
            .copied_message
            .is_some_and(|(_, t)| t.elapsed() >= Duration::from_millis(1600))
        {
            self.copied_message = None;
        }
        if let Some(browser) = &self.side_browser
            && self.side_panel_open
            && self.side_panel_tab == SidePanelTab::Browser
        {
            let next = browser.nav_state();
            if next != self.browser_state {
                self.browser_state = next;
                advanced = true;
            }
        }

        if self.sync_execution_dock_plan_completion() {
            advanced = true;
        }

        // Periodically refresh the subagent transcript when a subagent is open in the Execution Dock.
        if let Some(ExecutionDockTab::Subagent(cid)) = self.execution_dock_tab
            && let Some(updated) = self
                .active_session_subagents()
                .into_iter()
                .find(|s| s.child_thread_id == cid)
        {
            let became_terminal = self.subagent_last_status == Some(SubagentRunStatus::Running)
                && updated.status != SubagentRunStatus::Running;
            if self.subagent_last_status != Some(updated.status) {
                self.subagent_last_status = Some(updated.status);
                advanced = true;
            }
            if became_terminal
                || (updated.status == SubagentRunStatus::Running
                    && self
                        .last_subagent_poll_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(1200)))
            {
                self.refresh_subagent_events(cx);
            }
        }
        advanced
    }

    pub(super) fn font_input(&self, target: FontTarget) -> &Entity<TextInput> {
        match target {
            FontTarget::Ui => &self.ui_font_input,
            FontTarget::Code => &self.code_font_input,
            FontTarget::Terminal => &self.terminal_font_input,
        }
    }

    pub(super) fn sync_appearance(&mut self, cx: &mut Context<Self>) {
        let palette = self.theme();
        for input in [
            &self.prompt_input,
            &self.sidebar_search_input,
            &self.rename_input,
            &self.peer_input,
            &self.provider_name_input,
            &self.api_key_input,
            &self.base_url_input,
            &self.fetch_models_search_input,
            &self.context_window_input,
            &self.max_output_tokens_input,
            &self.acp_command_input,
            &self.acp_args_input,
            &self.env_pair_uri_input,
            &self.ssh_target_input,
            &self.ssh_port_input,
            &self.ssh_key_input,
            &self.env_name_input,
            &self.env_token_input,
            &self.env_route_label_input,
            &self.env_route_addr_input,
            &self.env_route_extra_input,
            &self.remote_project_path_input,
            &self.worktree_branch_input,
            &self.ui_font_input,
            &self.code_font_input,
            &self.terminal_font_input,
            &self.model_search_input,
            &self.new_session_search_input,
            &self.browser_url_input,
        ] {
            input.update(cx, |i, cx| i.apply_theme(palette, cx));
        }
        for row in &self.provider_model_inputs {
            row.input.update(cx, |i, cx| i.apply_theme(palette, cx));
        }
        if let Some(browser) = &self.side_browser {
            browser.set_background(rgb(palette.canvas), cx);
        }
        self.sync_terminals_appearance(cx);
        cx.notify();
    }

    pub(super) fn set_theme_preset(&mut self, preset: ThemePreset, cx: &mut Context<Self>) {
        self.appearance.config.theme = preset;
        self.appearance.save();
        self.sync_appearance(cx);
    }

    pub(super) fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.appearance.config.mode = mode;
        self.appearance.save();
        self.sync_appearance(cx);
    }

    pub(super) fn apply_font_choice(
        &mut self,
        target: FontTarget,
        font: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = font.trim().to_string();
        self.appearance.set_font(target, trimmed.clone());
        self.font_input(target)
            .clone()
            .update(cx, |i, cx| i.set_text(trimmed, w, cx));
        self.open_font_picker = None;
        if target == FontTarget::Terminal {
            self.sync_terminals_appearance(cx);
        }
        cx.notify();
    }

    pub(super) fn adjust_font_size(
        &mut self,
        target: FontTarget,
        delta: i16,
        cx: &mut Context<Self>,
    ) {
        self.appearance.adjust_font_size(target, delta);
        if target == FontTarget::Terminal {
            self.sync_terminals_appearance(cx);
        }
        cx.notify();
    }

    pub(super) fn reset_font(
        &mut self,
        target: FontTarget,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.appearance.reset_font(target);
        self.font_input(target)
            .clone()
            .update(cx, |i, cx| i.set_text("", w, cx));
        if self.open_font_picker == Some(target) {
            self.open_font_picker = None;
        }
        if target == FontTarget::Terminal {
            self.sync_terminals_appearance(cx);
        }
        cx.notify();
    }

    pub(super) fn close_font_picker_and_revert(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.open_font_picker.take() {
            let committed = self.appearance.font_value(target).to_string();
            self.font_input(target)
                .clone()
                .update(cx, |i, cx| i.set_text(committed, w, cx));
            cx.notify();
        }
    }

    pub(super) fn reset_typography(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.appearance.reset_typography();
        self.open_font_picker = None;
        for target in [FontTarget::Ui, FontTarget::Code, FontTarget::Terminal] {
            self.font_input(target)
                .clone()
                .update(cx, |i, cx| i.set_text("", w, cx));
        }
        self.sync_terminals_appearance(cx);
        cx.notify();
    }

    pub(super) fn active_thread_summary(&self) -> Option<&ThreadSummary> {
        let tid = self.active_thread?;
        self.threads.iter().find(|t| t.id == tid)
    }

    pub(super) fn active_repo_root_for_worktrees(&self) -> Option<String> {
        if let Some(t) = self.active_thread_summary() {
            return t.effective_project_root().map(ToOwned::to_owned);
        }
        self.active_project().map(|p| p.path.clone())
    }

    pub(super) fn effective_project_dir(&self) -> Option<PathBuf> {
        if self.is_remote_active() {
            return None;
        }
        if let Some(tid) = self.active_thread
            && let Some(p) = self
                .threads
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| t.worktree.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
        {
            return Some(p);
        }
        if self.active_thread.is_none()
            && let DraftWorktreeTarget::ExistingWorktree { ref path, .. } =
                self.draft_worktree_target
        {
            let p = PathBuf::from(path);
            if p.is_dir() {
                return Some(p);
            }
        }
        self.active_project()
            .map(|p| PathBuf::from(&p.path))
            .filter(|p| p.is_dir())
    }

    pub(super) fn copy_message_content(
        &mut self,
        idx: usize,
        content: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(content));
        self.copied_message = Some((idx, Instant::now()));
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn jump_to_event_index(
        &mut self,
        event_idx: usize,
        turn_idx: usize,
        cx: &mut Context<Self>,
    ) {
        self.last_jumped_turn = Some(turn_idx);
        self.unpin_auto_scroll();
        self.scroll_handle.scroll_to_top_of_item(event_idx);
        cx.notify();
    }

    pub(super) fn handle_key_down(
        &mut self,
        ev: &KeyDownEvent,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.new_session_modal_open && self.recording_keybinding.is_none() {
            let ks = &ev.keystroke;
            let cmd_only = ks.modifiers.platform
                && !ks.modifiers.alt
                && !ks.modifiers.control
                && !ks.modifiers.shift;
            if cmd_only && ks.key.len() == 1 {
                let b = ks.key.as_bytes()[0];
                if (b'1'..=b'9').contains(&b) {
                    let slot = (b - b'1') as usize;
                    if self.select_new_session_project_slot(slot, w, cx) {
                        cx.stop_propagation();
                    }
                    return;
                }
                if b.eq_ignore_ascii_case(&b'p') {
                    let items = self.build_new_session_items();
                    if let Some(NewSessionItem::Project { project, .. }) =
                        items.get(self.new_session_picker_idx)
                    {
                        let pid = project.id.clone();
                        self.toggle_pin_project_in_modal(&pid, cx);
                        cx.stop_propagation();
                    }
                    return;
                }
            }
            if ks.modifiers.platform
                && ks.modifiers.alt
                && !ks.modifiers.control
                && ks.key.eq_ignore_ascii_case("n")
            {
                self.start_new_session_no_project(w, cx);
                cx.stop_propagation();
                return;
            }
            if ks.key.eq_ignore_ascii_case("backspace")
                && !ks.modifiers.platform
                && !ks.modifiers.control
                && !ks.modifiers.alt
                && self.new_session_search_query.is_empty()
            {
                self.close_new_session_modal(w, cx);
                cx.stop_propagation();
                return;
            }
        }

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

    pub(super) fn apply_keybindings_live(&self, cx: &mut Context<Self>) {
        let kb = self.keybindings.clone();
        cx.defer(move |cx| kb.apply_all(cx));
    }

    pub(super) fn reset_keybinding(&mut self, action: KeybindingAction, cx: &mut Context<Self>) {
        self.keybindings.reset_binding(action);
        self.recording_keybinding = None;
        self.apply_keybindings_live(cx);
        self.show_toast(
            format!("Reset \"{}\" to default.", action.label()),
            false,
            cx,
        );
    }

    pub(super) fn reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        self.keybindings.reset_all();
        self.recording_keybinding = None;
        self.apply_keybindings_live(cx);
        self.show_toast("All shortcuts reset to defaults.", false, cx);
    }

    pub(super) fn on_toggle_settings(
        &mut self,
        _: &ToggleSettings,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = self.settings_open.is_none().then_some(SettingsTab::General);
        self.set_settings_open(next, cx);
    }

    pub(super) fn on_toggle_sidebar(
        &mut self,
        _: &ToggleSidebar,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_sidebar_open(!self.sidebar_open, cx);
    }

    pub(super) fn on_focus_composer(
        &mut self,
        _: &FocusComposer,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_open = None;
        self.focus_prompt(w, cx);
        cx.notify();
    }

    pub(super) fn on_toggle_message_style(
        &mut self,
        _: &ToggleMessageStyle,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.message_style = match self.message_style {
            MessageStyle::Standard => MessageStyle::Subtle,
            MessageStyle::Subtle => MessageStyle::Standard,
        };
        cx.notify();
    }

    pub(super) fn on_copy_selection(
        &mut self,
        _: &CopySelection,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selected) = self.text_selection.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
        }
    }

    fn has_blocking_overlay_open(&self) -> bool {
        self.lightbox_image.is_some()
            || self.remote_project_modal_open
            || self.new_session_modal_open
            || self.settings_open.is_some()
    }

    fn has_any_overlay_open(&self) -> bool {
        self.has_blocking_overlay_open()
            || self.composer_popover.is_some()
            || self.composer_trigger.is_some()
            || self.snooze_menu.is_some()
            || self.thread_menu.is_some()
            || self.project_menu_open
            || self.workspace_card_popover_open
    }

    fn side_browser_visible(&self) -> bool {
        self.side_panel_open
            && self.side_panel_tab == SidePanelTab::Browser
            && self.side_browser.is_some()
    }

    /// Keep GPUI window focus healthy across modal opens, input unmounts, and backdrop clicks
    /// so `Escape` and workspace shortcuts never go dead.
    pub(super) fn ensure_window_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_focus_fetch_search && self.fetch_models_modal_open {
            self.pending_focus_fetch_search = false;
            let fh = self.fetch_models_search_input.focus_handle(cx);
            window.focus(&fh, cx);
            return;
        }
        if self.pending_focus_remote_project && self.remote_project_modal_open {
            self.pending_focus_remote_project = false;
            let fh = self.remote_project_path_input.focus_handle(cx);
            window.focus(&fh, cx);
            return;
        }
        if self.has_blocking_overlay_open() && self.active_terminal_is_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
            return;
        }
        if !self.focus_handle.contains_focused(window, cx)
            && (!self.side_browser_visible() || self.has_any_overlay_open())
        {
            window.focus(&self.focus_handle, cx);
        }
    }

    pub(crate) fn on_escape(&mut self, _: &EscapeAction, w: &mut Window, cx: &mut Context<Self>) {
        // Layer 1: Topmost full-screen / cross-surface modals.
        if self.lightbox_image.take().is_some() {
            if self.settings_open.is_some() {
                w.focus(&self.focus_handle, cx);
            } else {
                self.focus_prompt(w, cx);
            }
            cx.notify();
            return;
        }
        if self.remote_project_modal_open {
            self.close_remote_project_modal(w, cx);
            return;
        }
        if self.new_session_modal_open {
            self.close_new_session_modal(w, cx);
            return;
        }

        // Layer 2: Settings modal owns Esc strictly inside-out while open so background
        // workspace popovers, selections, or passive toasts never swallow Esc.
        if self.settings_open.is_some() {
            if self.recording_keybinding.take().is_some() {
                w.focus(&self.focus_handle, cx);
                cx.notify();
                return;
            }
            if self.open_font_picker.is_some() {
                self.close_font_picker_and_revert(w, cx);
                w.focus(&self.focus_handle, cx);
                return;
            }
            if self.env_row_menu.take().is_some() {
                w.focus(&self.focus_handle, cx);
                cx.notify();
                return;
            }
            if self.fetch_models_modal_open {
                self.close_fetch_models_modal(cx);
                w.focus(&self.focus_handle, cx);
                return;
            }
            if self.env_dialog_open {
                if !self.ssh_setup_running {
                    self.close_env_dialog(cx);
                    w.focus(&self.focus_handle, cx);
                }
                return;
            }
            if self.open_model_protocol_row.take().is_some() {
                w.focus(&self.focus_handle, cx);
                cx.notify();
                return;
            }
            if self.provider_add_open || self.expanded_provider_id.is_some() {
                self.collapse_provider_editors(cx);
                w.focus(&self.focus_handle, cx);
                return;
            }
            self.set_settings_open(None, cx);
            self.focus_prompt(w, cx);
            return;
        }

        // Layer 3: Floating popovers and context menus over the workspace.
        if self.composer_trigger.is_some() {
            self.composer_trigger = None;
            self.composer_candidates.clear();
            self.composer_selected_idx = 0;
            cx.notify();
            return;
        }
        if self.composer_popover.take().is_some() {
            self.popover_opened_at = None;
            self.effort_slider_dragging = false;
            self.focus_prompt(w, cx);
            cx.notify();
            return;
        }
        if self.snooze_menu.take().is_some() {
            self.snooze_menu_opened_at = None;
            w.focus(&self.focus_handle, cx);
            cx.notify();
            return;
        }
        if self.thread_menu.take().is_some() {
            self.menu_opened_at = None;
            w.focus(&self.focus_handle, cx);
            cx.notify();
            return;
        }
        if self.project_menu_open {
            self.project_menu_open = false;
            self.project_menu_opened_at = None;
            w.focus(&self.focus_handle, cx);
            cx.notify();
            return;
        }
        if self.workspace_card_popover_open {
            self.workspace_card_popover_open = false;
            w.focus(&self.focus_handle, cx);
            cx.notify();
            return;
        }

        // Layer 4: Let focused PTY terminal handle bare Esc when no overlay sits above it.
        if self.active_terminal_is_focused(w, cx) {
            return;
        }

        // Layer 5: Inline workspace modes, selections, search, and passive toasts.
        if self.renaming_thread.take().is_some() {
            self.focus_prompt(w, cx);
            cx.notify();
            return;
        }
        if self.execution_dock_tab.is_some() {
            self.close_execution_dock(cx);
            return;
        }
        if self.text_selection.has_selection() {
            self.text_selection.clear();
            cx.notify();
            return;
        }
        if !self.sidebar_search_query.is_empty()
            || self.sidebar_search_input.focus_handle(cx).is_focused(w)
        {
            self.clear_sidebar_search(w, cx);
            self.focus_prompt(w, cx);
            return;
        }
        if self.toast.take().is_some() {
            cx.notify();
        }
    }

    fn cycle_thread(&mut self, delta: isize, cx: &mut Context<Self>) {
        let now = Utc::now();
        let visible: Vec<ThreadId> = self
            .threads
            .iter()
            .filter(|t| !t.archived && !t.is_snoozed(now))
            .map(|t| t.id)
            .collect();
        if visible.is_empty() {
            return;
        }
        let curr = self
            .active_thread
            .and_then(|id| visible.iter().position(|t| *t == id))
            .unwrap_or(0) as isize;
        let next = (curr + delta).rem_euclid(visible.len() as isize) as usize;
        self.select_thread(visible[next], cx);
    }

    pub(super) fn on_prev_thread(
        &mut self,
        _: &PrevThread,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_thread(-1, cx);
    }

    pub(super) fn on_next_thread(
        &mut self,
        _: &NextThread,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_thread(1, cx);
    }

    fn select_slot(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.settings_open.is_some() {
            let tabs = [
                SettingsTab::General,
                SettingsTab::Appearance,
                SettingsTab::Keybindings,
                SettingsTab::Environments,
                SettingsTab::Providers,
                SettingsTab::Execution,
                SettingsTab::Mesh,
                SettingsTab::Access,
            ];
            let tab = tabs[idx.min(tabs.len() - 1)];
            self.set_settings_open(Some(tab), cx);
        } else if let Some(tid) = {
            let now = Utc::now();
            self.threads
                .iter()
                .filter(|t| !t.archived && !t.is_snoozed(now))
                .nth(idx)
                .map(|t| t.id)
        } {
            self.select_thread(tid, cx);
        }
    }

    pub(super) fn on_select_slot_1(
        &mut self,
        _: &SelectSlot1,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.new_session_modal_open {
            self.select_new_session_project_slot(0, w, cx);
            return;
        }
        self.select_slot(0, cx);
    }
    pub(super) fn on_select_slot_2(
        &mut self,
        _: &SelectSlot2,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.new_session_modal_open {
            self.select_new_session_project_slot(1, w, cx);
            return;
        }
        self.select_slot(1, cx);
    }
    pub(super) fn on_select_slot_3(
        &mut self,
        _: &SelectSlot3,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.new_session_modal_open {
            self.select_new_session_project_slot(2, w, cx);
            return;
        }
        self.select_slot(2, cx);
    }
    pub(super) fn on_select_slot_4(
        &mut self,
        _: &SelectSlot4,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.new_session_modal_open {
            self.select_new_session_project_slot(3, w, cx);
            return;
        }
        self.select_slot(3, cx);
    }

    pub(super) fn on_refresh_daemon(
        &mut self,
        _: &RefreshDaemon,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_from_daemon(cx);
        self.sync_all_other_environments(cx);
        let name = self.env_display_name(&self.active_env_id);
        self.show_toast(format!("Synced with {name}."), false, cx);
    }

    pub(super) fn on_close_window(
        &mut self,
        _: &CloseWindow,
        w: &mut Window,
        _: &mut Context<Self>,
    ) {
        w.remove_window();
    }

    pub(super) fn start_sync_loop(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(2500))
                    .await;
                let ok = this.update(cx, |app, cx| {
                    app.bg_env_sync_tick = app.bg_env_sync_tick.wrapping_add(1);
                    if !app.is_active_thread_running() {
                        app.refresh_from_daemon(cx);
                    }
                    if app.bg_env_sync_tick.is_multiple_of(2) {
                        app.sync_all_other_environments(cx);
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn refresh_from_daemon(&mut self, cx: &mut Context<Self>) {
        let req_env_id = self.active_env_id.clone();
        // Avoid piling up overlapping background polls on a slow remote server unless we are
        // actively loading a newly clicked thread's events.
        let already_syncing = !self.syncing_envs.insert(req_env_id.clone());
        if already_syncing && self.loading_thread.is_none() {
            return;
        }
        let env_cfg = self.active_env().clone();
        let hint = self
            .env_states
            .get(&req_env_id)
            .and_then(|s| s.active_route_id.clone());
        let ipc = self.ipc.clone();
        let tunnels = self.ssh_tunnels.clone();
        let active_tid = self.active_thread;

        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    let mut reqs = vec![
                        LocalIpcRequest::Status,
                        LocalIpcRequest::ListThreads,
                        LocalIpcRequest::ListPresence,
                        LocalIpcRequest::ListPeers,
                        LocalIpcRequest::ListApprovals,
                        LocalIpcRequest::GetRuntimeSettings,
                    ];
                    if let Some(thread_id) = active_tid {
                        reqs.push(LocalIpcRequest::GetThreadEvents { thread_id });
                    }
                    let (route_id, rtt_ms, resp_vec) =
                        ipc.call_env_batch(&env_cfg, hint.as_deref(), &reqs, &tunnels)?;
                    let mut resps = resp_vec.into_iter();
                    let status = resps.next().ok_or_else(|| "missing status".to_string())?;
                    let threads = resps.next();
                    let presence = resps.next();
                    let peers = resps.next();
                    let approvals = resps.next();
                    let runtime_cfg = resps.next();
                    let events = resps.next();
                    Ok::<_, String>((
                        route_id,
                        rtt_ms,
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
                app.syncing_envs.remove(&req_env_id);
                match snap {
                    Ok((
                        route_id,
                        rtt_ms,
                        status,
                        threads,
                        presence,
                        peers,
                        approvals,
                        runtime_cfg,
                        events,
                    )) => {
                        // Always update per-environment live state cache.
                        {
                            let st = app.env_states.entry(req_env_id.clone()).or_default();
                            st.status = EnvConnectionStatus::Connected;
                            st.active_route_id = Some(route_id.clone());
                            st.active_route_rtt_ms = Some(rtt_ms);
                            st.route_health
                                .insert(route_id, RouteHealth::Reachable { latency_ms: rtt_ms });
                            st.last_synced_at = Some(Instant::now());
                            if let LocalIpcResponse::Status {
                                ref profile,
                                ref islands,
                                ref direct_addrs,
                                ref remote_listen_addr,
                            } = status
                            {
                                if let Some(cfg) = app.env_store.get_mut(&req_env_id)
                                    && cfg.whale_id.is_none()
                                {
                                    cfg.whale_id = Some(profile.whale_id.clone());
                                }
                                st.profile = Some(profile.clone());
                                st.islands = islands.clone();
                                st.direct_addrs = direct_addrs.clone();
                                st.remote_listen_addr = remote_listen_addr.clone();
                            }
                            if let Some(LocalIpcResponse::Threads(ref list)) = threads {
                                st.threads = list.clone();
                            }
                            if let Some(LocalIpcResponse::Presence(ref p)) = presence {
                                st.presence = p.clone();
                            }
                            if let Some(LocalIpcResponse::Peers(ref p)) = peers {
                                st.peers = p.clone();
                            }
                            if let Some(LocalIpcResponse::Approvals(ref a)) = approvals {
                                st.approvals = a.clone();
                            }
                            if let Some(LocalIpcResponse::RuntimeSettings(ref rt)) = runtime_cfg {
                                st.runtime_settings = Some(rt.clone());
                            }
                        }

                        // Ignore stale responses if the user already switched active environments.
                        if app.active_env_id != req_env_id {
                            cx.notify();
                            return;
                        }

                        app.daemon_online = true;
                        if let Some(LocalIpcResponse::RuntimeSettings(rt)) = runtime_cfg {
                            let seed = !app.llm_synced_once;
                            app.runtime_settings = rt;
                            if seed {
                                app.llm_synced_once = true;
                                if app.settings_target_env_id == req_env_id
                                    && let Some(active) = app.active_provider().cloned()
                                {
                                    app.load_provider_into_form_silent(&active, cx);
                                }
                                app.refresh_workspace_info(cx);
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
                            let old: HashMap<ThreadId, String> = app
                                .threads
                                .iter()
                                .map(|t| (t.id, t.title.clone()))
                                .collect();
                            for item in &list {
                                if let Some(prev) = old.get(&item.id)
                                    && prev != &item.title
                                    && !app.title_anims.contains_key(&item.id)
                                {
                                    app.start_title_animation(item.id, prev, &item.title, cx);
                                }
                            }
                            if let Some(st) = app.env_states.get_mut(&req_env_id) {
                                st.threads = list;
                            }
                            app.rebuild_unified_threads();
                        }
                        if let Some(LocalIpcResponse::Presence(l)) = presence {
                            app.presence = l;
                        }
                        if let Some(LocalIpcResponse::Peers(p)) = peers {
                            app.peers = p;
                        }
                        if let Some(LocalIpcResponse::Approvals(a)) = approvals {
                            app.approvals = a;
                        }
                        if let Some(LocalIpcResponse::ThreadEvents(ev)) = events {
                            if app.active_thread == active_tid {
                                let is_streaming_this = active_tid
                                    .is_some_and(|tid| app.active_streams.contains_key(&tid));
                                let is_initial_load = app.loading_thread == active_tid;
                                if !is_streaming_this || is_initial_load {
                                    app.events = ev;
                                    app.warm_image_cache_for_events();
                                    app.sync_execution_dock_plan_completion();
                                }
                                if is_initial_load {
                                    app.loading_thread = None;
                                    if app.auto_scroll_pinned {
                                        app.pending_scroll_to_bottom = true;
                                    }
                                }
                            }
                        } else if active_tid.is_none() {
                            app.loading_thread = None;
                        }
                    }
                    Err(err) => {
                        {
                            let st = app.env_states.entry(req_env_id.clone()).or_default();
                            st.status = EnvConnectionStatus::Error(err);
                        }
                        if app.active_env_id == req_env_id {
                            app.daemon_online = false;
                            if req_env_id == LOCAL_ENVIRONMENT_ID && !app.auto_start_attempted {
                                app.auto_start_attempted = true;
                                app.start_local_daemon(cx);
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn start_local_daemon(&mut self, cx: &mut Context<Self>) {
        // Avoid spawning a duplicate if our managed daemon child is still running.
        if let Some(child) = self.managed_daemon.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            return;
        }
        match self.ipc.spawn_local_daemon("mac-whale") {
            Ok(child) => {
                self.managed_daemon = Some(child);
                let st = self
                    .env_states
                    .entry(LOCAL_ENVIRONMENT_ID.to_string())
                    .or_default();
                st.status = EnvConnectionStatus::Connecting;
                let ipc = self.ipc.clone();
                cx.spawn(async move |this, cx| {
                    for _ in 0..80 {
                        cx.background_executor()
                            .timer(Duration::from_millis(25))
                            .await;
                        if ipc.is_socket_ready() {
                            break;
                        }
                    }
                    let _ = this.update(cx, |app, cx| {
                        app.sync_environment(LOCAL_ENVIRONMENT_ID.to_string(), cx);
                    });
                })
                .detach();
            }
            Err(err) => {
                let st = self
                    .env_states
                    .entry(LOCAL_ENVIRONMENT_ID.to_string())
                    .or_default();
                st.status = EnvConnectionStatus::Error(err.clone());
                self.show_toast(err, true, cx);
            }
        }
    }

    pub(super) fn create_new_thread(&mut self, cx: &mut Context<Self>) {
        self.settings_open = None;
        self.project_menu_open = false;
        self.thread_menu = None;
        self.composer_popover = None;
        self.active_thread = None;
        self.loading_thread = None;
        self.pending_draft_stream_id = None;
        self.draft_worktree_target = DraftWorktreeTarget::Local;
        self.events.clear();
        self.expanded_items.clear();
        self.expanded_full_items.clear();
        self.text_selection.clear();
        self.auto_scroll_pinned = true;
        self.pending_scroll_to_bottom = true;
        self.toast = None;
        if !self.daemon_online {
            if self.is_remote_active() {
                self.refresh_from_daemon(cx);
            } else {
                self.start_local_daemon(cx);
            }
        }
        cx.notify();
    }

    pub(super) fn select_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let was_unread = self.unread_threads.remove(&thread_id);
        let owner_env = self.thread_env_id(thread_id);
        if self.active_thread == Some(thread_id)
            && self.active_env_id == owner_env
            && self.loading_thread.is_none()
        {
            self.settings_open = None;
            if was_unread {
                cx.notify();
            }
            return;
        }
        self.switch_workspace_env_context(owner_env, cx);
        self.settings_open = None;
        self.project_menu_open = false;
        self.thread_menu = None;
        self.composer_popover = None;
        self.active_thread = Some(thread_id);
        self.loading_thread = Some(thread_id);
        self.pending_draft_stream_id = None;
        self.reset_execution_dock();
        self.events.clear();
        self.expanded_items.clear();
        self.expanded_full_items.clear();
        self.text_selection.clear();
        self.auto_scroll_pinned = true;
        self.pending_scroll_to_bottom = true;
        self.ensure_anim_loop(cx);
        cx.notify();
        self.refresh_from_daemon(cx);
        self.refresh_workspace_info(cx);
    }

    pub(super) fn active_project(&self) -> Option<&ProjectEntry> {
        let id = self.runtime_settings.active_project_id.as_deref()?;
        self.runtime_settings.projects.iter().find(|p| p.id == id)
    }

    pub(super) fn project_label_for_worktree(&self, worktree: Option<&str>) -> Option<String> {
        let wt = worktree.map(str::trim).filter(|s| !s.is_empty())?;
        if let Some(p) = self.runtime_settings.projects.iter().find(|p| p.path == wt) {
            return Some(p.name.clone());
        }
        for st in self.env_states.values() {
            if let Some(rt) = st.runtime_settings.as_ref()
                && let Some(p) = rt.projects.iter().find(|p| p.path == wt)
            {
                return Some(p.name.clone());
            }
        }
        std::path::Path::new(wt)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| Some(wt.to_string()))
    }

    pub(super) fn active_session_project_label(&self) -> Option<String> {
        if let Some(tid) = self.active_thread
            && let Some(t) = self.threads.iter().find(|t| t.id == tid)
        {
            return self.project_label_for_worktree(t.effective_project_root());
        }
        self.active_project().map(|p| p.name.clone())
    }

    pub(super) fn toggle_project_collapsed(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.collapsed_projects.remove(&key) {
            self.collapsed_projects.insert(key);
        }
        cx.notify();
    }

    pub(super) fn thread_count_for_scope(&self, project_path: Option<&str>) -> usize {
        self.threads
            .iter()
            .filter(|t| !t.archived)
            .filter(|t| match project_path {
                Some(path) => t.effective_project_root() == Some(path),
                None => t.effective_project_root().is_none(),
            })
            .count()
    }

    pub(super) fn toggle_project_menu(&mut self, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.composer_popover = None;
        self.project_menu_open = !self.project_menu_open;
        self.project_menu_opened_at = self.project_menu_open.then(Instant::now);
        if self.project_menu_open {
            self.ensure_anim_loop(cx);
        }
        cx.notify();
    }

    pub(super) fn select_project(&mut self, project_id: Option<String>, cx: &mut Context<Self>) {
        if let Some(ref pid) = project_id {
            self.appearance
                .touch_project_used(pid, Utc::now().timestamp_millis());
        }
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        self.active_thread = None;
        self.loading_thread = None;
        self.pending_draft_stream_id = None;
        self.draft_worktree_target = DraftWorktreeTarget::Local;
        self.worktrees_snapshot = None;
        self.worktrees_snapshot_root = None;
        self.reset_execution_dock();
        self.events.clear();
        self.expanded_items.clear();
        self.expanded_full_items.clear();
        self.spawn_runtime_ipc(
            LocalIpcRequest::SelectProject { project_id },
            None,
            false,
            cx,
        );
    }

    pub(super) fn open_add_project_picker(&mut self, cx: &mut Context<Self>) {
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        if self.is_remote_active() {
            self.open_remote_project_modal(self.active_env_id.clone(), cx);
            return;
        }
        cx.notify();

        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select Project Folder".into()),
        });
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(chosen) = paths.into_iter().next() else {
                return;
            };
            let path = chosen.to_string_lossy().into_owned();
            let res = cx
                .background_executor()
                .spawn(async move {
                    ipc.call(&LocalIpcRequest::AddProject {
                        path,
                        name: None,
                        make_active: true,
                    })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.active_thread = None;
                app.loading_thread = None;
                app.events.clear();
                app.apply_env_runtime_ipc_result(
                    LOCAL_ENVIRONMENT_ID,
                    res,
                    Some("Added project.".into()),
                    false,
                    cx,
                );
            });
        })
        .detach();
    }

    pub(super) fn remove_project_for_env(
        &mut self,
        env_id: String,
        id: String,
        cx: &mut Context<Self>,
    ) {
        self.spawn_env_runtime_ipc(
            env_id,
            LocalIpcRequest::RemoveProject { id },
            Some("Removed project.".into()),
            false,
            cx,
        );
    }

    fn alloc_image_id(&mut self) -> u64 {
        let id = self.next_image_id;
        self.next_image_id = self.next_image_id.wrapping_add(1).max(1);
        id
    }

    pub(super) fn warm_image_cache_for_events(&mut self) {
        for ev in &self.events {
            if let ThreadEvent::UserMessage { images, .. } = ev {
                for att in images {
                    let key = attachment_cache_key(att);
                    if !self.image_preview_cache.contains_key(&key)
                        && let Some(decoded) = decode_attachment_preview(att)
                    {
                        self.image_preview_cache.insert(key, decoded);
                    }
                }
            }
        }
    }

    pub(super) fn handle_pasted_images(
        &mut self,
        images: Vec<Image>,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let mut added = 0usize;
        let mut last_err = None;
        for img_data in images {
            if self.pending_images.len() >= MAX_PENDING_IMAGES {
                last_err = Some(format!("Maximum {MAX_PENDING_IMAGES} images per message."));
                break;
            }
            let id = self.alloc_image_id();
            match pending_from_gpui_image(img_data, id, self.pending_images.len()) {
                Ok(p) => {
                    self.pending_images.push(p);
                    added += 1;
                }
                Err(e) => last_err = Some(e),
            }
        }
        for path in paths {
            let id = self.alloc_image_id();
            let probe = std::fs::read(&path);
            let is_image = probe
                .as_ref()
                .ok()
                .is_some_and(|b| !b.is_empty() && detect_image_format(Some(&path), b).is_some());
            if is_image {
                if self.pending_images.len() >= MAX_PENDING_IMAGES {
                    last_err = Some(format!("Maximum {MAX_PENDING_IMAGES} images per message."));
                    break;
                }
                match load_image_from_path(&path, id) {
                    Ok(p) => {
                        self.pending_images.push(p);
                        added += 1;
                    }
                    Err(e) => last_err = Some(e),
                }
            } else {
                if self.pending_files.len() >= MAX_PENDING_FILES {
                    last_err = Some(format!("Maximum {MAX_PENDING_FILES} files per message."));
                    break;
                }
                match load_file_from_path(&path, id) {
                    Ok(f) => {
                        self.pending_files.push(f);
                        added += 1;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
        }
        if let Some(err) = last_err {
            self.show_toast(err, true, cx);
        } else if added > 0 {
            cx.notify();
        }
    }

    pub(super) fn attach_image_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.handle_pasted_images(Vec::new(), paths, cx);
    }

    pub(super) fn open_image_picker(&mut self, cx: &mut Context<Self>) {
        self.composer_popover = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach Files or Images".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |app, cx| app.attach_image_paths(paths, cx));
        })
        .detach();
    }

    pub(super) fn remove_pending_image(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending_images.retain(|img| img.id != id);
        cx.notify();
    }

    pub(super) fn remove_pending_file(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending_files.retain(|f| f.id != id);
        cx.notify();
    }

    fn ensure_project_files_and_skills_loaded(&mut self, cx: &mut Context<Self>) {
        let proj_root = self.effective_project_dir();
        if self.project_files_root == proj_root
            && (!self.project_files_cache.is_empty() || proj_root.is_none())
        {
            return;
        }
        self.project_files_root = proj_root.clone();
        self.skills_cache = discover_skills(proj_root.as_deref());
        let Some(root) = proj_root else {
            self.project_files_cache.clear();
            return;
        };
        let target = root.clone();
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { collect_project_files(&root) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.project_files_root.as_ref() == Some(&target) {
                    app.project_files_cache = files;
                    let (text, cursor) = {
                        let input = app.prompt_input.read(cx);
                        (input.text(), input.cursor_offset())
                    };
                    app.recompute_composer_candidates(&text, cursor);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn recompute_composer_candidates(&mut self, text: &str, cursor: usize) {
        let Some(trigger) = parse_active_trigger_at(text, cursor) else {
            self.composer_trigger = None;
            self.composer_candidates.clear();
            self.composer_selected_idx = 0;
            return;
        };
        let active_wt = self
            .effective_project_dir()
            .map(|p| p.to_string_lossy().into_owned());
        let mut sorted_threads: Vec<&ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| Some(t.id) != self.active_thread)
            .collect();
        sorted_threads.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let sessions: Vec<SessionCandidateInput> = sorted_threads
            .into_iter()
            .map(|t| {
                let id_str = t.id.0.to_string();
                let short_id = &id_str[..id_str.len().min(8)];
                let proj_opt = self.project_label_for_worktree(t.effective_project_root());
                let badge_text = project_monogram(proj_opt.as_deref());
                let (badge_bg, badge_fg) = project_badge_palette(proj_opt.as_deref());
                let proj = proj_opt.unwrap_or_else(|| "No Project".into());
                let detail = if t.archived {
                    format!("{proj} · settled · {short_id}")
                } else {
                    format!("{proj} · {short_id}")
                };
                let same_project = active_wt.is_some()
                    && (t.worktree == active_wt
                        || t.effective_project_root() == active_wt.as_deref());
                SessionCandidateInput {
                    id: id_str,
                    title: t.title.clone(),
                    detail,
                    badge_text,
                    badge_bg,
                    badge_fg,
                    same_project,
                    archived: t.archived,
                }
            })
            .collect();
        let candidates = build_candidates(
            &trigger,
            &self.project_files_cache,
            &sessions,
            &self.skills_cache,
        );
        if self.composer_selected_idx >= candidates.len() {
            self.composer_selected_idx = 0;
        }
        self.composer_trigger = Some(trigger);
        self.composer_candidates = candidates;
    }

    pub(super) fn update_composer_autocomplete(
        &mut self,
        text: &str,
        cursor: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(trigger) = parse_active_trigger_at(text, cursor) {
            if self.composer_popover.is_some() {
                self.composer_popover = None;
                self.popover_opened_at = None;
            }
            if matches!(trigger.kind, TriggerKind::Mention | TriggerKind::Skill) {
                self.ensure_project_files_and_skills_loaded(cx);
            }
            self.recompute_composer_candidates(text, cursor);
        } else {
            self.composer_trigger = None;
            self.composer_candidates.clear();
            self.composer_selected_idx = 0;
        }
        cx.notify();
    }

    pub(super) fn handle_composer_nav(
        &mut self,
        key: InputNavKey,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_trigger.is_none() || self.composer_candidates.is_empty() {
            match key {
                InputNavKey::Up => {
                    self.prompt_input
                        .update(cx, |i, cx| i.move_vertical(-1, false, w, cx));
                }
                InputNavKey::Down => {
                    self.prompt_input
                        .update(cx, |i, cx| i.move_vertical(1, false, w, cx));
                }
                InputNavKey::Tab => {}
            }
            return;
        }
        let len = self.composer_candidates.len();
        match key {
            InputNavKey::Up => {
                self.composer_selected_idx = (self.composer_selected_idx + len - 1) % len;
                self.composer_ac_scroll
                    .scroll_to_item(self.composer_selected_idx);
                cx.notify();
            }
            InputNavKey::Down => {
                self.composer_selected_idx = (self.composer_selected_idx + 1) % len;
                self.composer_ac_scroll
                    .scroll_to_item(self.composer_selected_idx);
                cx.notify();
            }
            InputNavKey::Tab => self.accept_composer_candidate(self.composer_selected_idx, w, cx),
        }
    }

    pub(super) fn accept_composer_candidate(
        &mut self,
        idx: usize,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(trigger), Some(cand)) = (
            self.composer_trigger.take(),
            self.composer_candidates.get(idx).cloned(),
        ) else {
            return;
        };
        self.composer_candidates.clear();
        self.composer_selected_idx = 0;
        if let Some(cmd) = cand.slash_cmd {
            if cmd.takes_arguments() {
                self.prompt_input.update(cx, |i, cx| {
                    i.replace_from(trigger.token_start, &cand.insert_text, w, cx)
                });
                self.focus_prompt(w, cx);
                cx.notify();
                return;
            }
            let has_other_text = {
                let text = self.prompt_input.read(cx).text();
                !text[..trigger.token_start.min(text.len())]
                    .trim()
                    .is_empty()
            };
            if has_other_text && !matches!(cmd, SlashCommand::New | SlashCommand::Clear) {
                self.prompt_input
                    .update(cx, |i, cx| i.replace_from(trigger.token_start, "", w, cx));
            } else {
                self.prompt_input.update(cx, |i, cx| i.clear(w, cx));
            }
            self.execute_slash_command(cmd, w, cx);
            return;
        }
        if let Some(sref) = cand.session_ref {
            let mention_color = if self.theme().is_dark {
                0x1fa89e
            } else {
                0x0f766e
            };
            self.prompt_input.update(cx, |i, cx| {
                i.insert_inline_mention(
                    trigger.token_start,
                    sref.raw_token,
                    &sref.title,
                    sref.badge_text,
                    sref.badge_bg,
                    sref.badge_fg,
                    mention_color,
                    w,
                    cx,
                );
            });
            self.focus_prompt(w, cx);
            cx.notify();
            return;
        }
        self.prompt_input.update(cx, |i, cx| {
            i.replace_from(trigger.token_start, &cand.insert_text, w, cx)
        });
        self.focus_prompt(w, cx);
        cx.notify();
    }

    fn execute_slash_command(&mut self, cmd: SlashCommand, w: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            SlashCommand::New | SlashCommand::Clear => {
                self.create_new_thread(cx);
                self.focus_prompt(w, cx);
            }
            SlashCommand::Model | SlashCommand::Effort => {
                self.toggle_composer_popover(ComposerPopover::ProviderModel, w, cx)
            }
            SlashCommand::Sandbox => self.toggle_composer_popover(ComposerPopover::Sandbox, w, cx),
            SlashCommand::Terminal => self.toggle_terminal(w, cx),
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
            SlashCommand::Settings => self.set_settings_open(Some(SettingsTab::General), cx),
            SlashCommand::Title => {
                if let Some(tid) = self.active_thread {
                    self.generate_thread_title(tid, cx);
                } else {
                    self.show_toast("Start a session first before generating a title.", false, cx);
                }
            }
            SlashCommand::Compact => self.send_prompt_text(
                "Summarize our conversation so far into a concise technical brief covering decisions made, files changed, and open next steps.".into(),
                w,
                cx,
            ),
            SlashCommand::Swarm => {
                if self.active_thread.is_some() {
                    self.send_prompt_text("/swarm".into(), w, cx);
                } else {
                    self.prompt_input
                        .update(cx, |i, cx| i.set_text("/swarm ", w, cx));
                    self.focus_prompt(w, cx);
                    self.show_toast(
                        "Type your task after /swarm to run with parallel subagents.",
                        false,
                        cx,
                    );
                }
            }
        }
    }

    pub(super) fn handle_prompt_submit(
        &mut self,
        text: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_trigger.is_some() && !self.composer_candidates.is_empty() {
            self.accept_composer_candidate(self.composer_selected_idx, w, cx);
            return;
        }
        if let Some(cmd) = SlashCommand::parse_exact(&text) {
            self.prompt_input.update(cx, |i, cx| i.clear(w, cx));
            self.execute_slash_command(cmd, w, cx);
            return;
        }
        self.send_prompt_text(text, w, cx);
    }

    pub(super) fn cancel_active_turn(&mut self, cx: &mut Context<Self>) {
        let Some(tid) = self.active_stream_thread_id() else {
            return;
        };
        let mut stopped = false;
        if let Some(flag) = self.stream_cancels.remove(&tid) {
            flag.store(true, Ordering::Relaxed);
            stopped = true;
        }
        if self.active_streams.remove(&tid).is_some() {
            stopped = true;
        }
        self.generating_titles.remove(&tid);
        if self.pending_draft_stream_id == Some(tid) {
            self.pending_draft_stream_id = None;
        }
        self.sync_execution_dock_plan_completion();
        if stopped {
            self.show_toast("Stopped current generation.", false, cx);
            self.refresh_from_daemon(cx);
        }
    }

    fn send_prompt_text(&mut self, prompt: String, w: &mut Window, cx: &mut Context<Self>) {
        if (prompt.trim().is_empty()
            && self.pending_images.is_empty()
            && self.pending_files.is_empty())
            || self.is_active_thread_running()
        {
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
            let label = self.env_display_name(&self.active_env_id);
            let msg = if self.is_remote_active() {
                format!("Remote server \"{label}\" is offline. Check its routes in Settings -> Environments.")
            } else {
                "Local daemon is still starting. Retry in a moment.".into()
            };
            self.show_toast(msg, true, cx);
            return;
        }

        self.prompt_input.update(cx, |i, cx| i.clear(w, cx));
        let drained = std::mem::take(&mut self.pending_images);
        let mut attachments = Vec::with_capacity(drained.len());
        for item in drained {
            self.image_preview_cache
                .insert(attachment_cache_key(&item.attachment), item.preview);
            attachments.push(item.attachment);
        }
        let file_attachments: Vec<dive_proto::FileAttachment> =
            std::mem::take(&mut self.pending_files)
                .into_iter()
                .map(|f| f.attachment)
                .collect();

        self.toast = None;
        if let Some(pid) = self.runtime_settings.active_project_id.clone() {
            self.appearance
                .touch_project_used(&pid, Utc::now().timestamp_millis());
        }

        // Sending a message to a settled or snoozed thread reactivates it immediately.
        if let Some(tid) = self.active_thread {
            self.unread_threads.remove(&tid);
            if let Some(t) = self.threads.iter_mut().find(|t| t.id == tid) {
                t.archived = false;
                t.snoozed_until = None;
                t.updated_at = Utc::now();
            }
        }

        let existing_tid = self.active_thread;
        let optimistic_tid = existing_tid.unwrap_or_default();
        if existing_tid.is_none() {
            self.pending_draft_stream_id = Some(optimistic_tid);
        }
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
            files: file_attachments.clone(),
            timestamp: Utc::now(),
        });

        let (stream_tx, stream_rx) = mpsc::channel::<TurnStreamChunk>();
        self.active_streams.insert(
            optimistic_tid,
            ActiveStreamState {
                thread_id: optimistic_tid,
                started_at: Instant::now(),
                reasoning_full: String::new(),
                reasoning_shown_chars: 0,
                content_full: String::new(),
                content_shown_chars: 0,
                step_briefs: Vec::new(),
                live_tools: Vec::new(),
                live_entries: Vec::new(),
                live_subagents: Vec::new(),
                live_handoff: None,
                next_live_entry_id: 0,
                live_work_expanded: self.appearance.working_expanded(),
                expanded_live_entries: HashSet::new(),
                reasoning_expanded: self.expand_reasoning_by_default,
                steps: 1,
                live_usage: Default::default(),
                live_context_tokens: 0,
                streamed_chars: 0,
                rx: stream_rx,
            },
        );
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.stream_cancels
            .insert(optimistic_tid, cancel_flag.clone());
        self.auto_scroll_pinned = true;
        self.pending_scroll_to_bottom = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        let ipc = self.ipc.clone();
        let req_env_id = self.active_env_id.clone();
        let env_cfg = self.active_env().clone();
        let route_hint = self
            .env_states
            .get(&req_env_id)
            .and_then(|s| s.active_route_id.clone());
        let tunnels = self.ssh_tunnels.clone();
        let active_project_path = self.active_project().map(|p| p.path.clone());
        let draft_wt_target = self.draft_worktree_target.clone();
        let custom_branch = self
            .worktree_branch_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        let custom_branch_opt = (!custom_branch.is_empty()).then_some(custom_branch);
        let title_src = prompt
            .trim_start()
            .get(..6)
            .filter(|p| p.eq_ignore_ascii_case("/swarm"))
            .and_then(|_| prompt.trim_start().get(6..))
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(prompt.trim());
        let initial_title = if !title_src.is_empty() {
            title_src.chars().take(42).collect()
        } else if let Some(f) = file_attachments.first() {
            format!("File: {}", f.filename)
        } else if let Some(name) = attachments.first().and_then(|a| a.filename.clone()) {
            format!("Image: {name}")
        } else {
            "Attachment Session".into()
        };

        cx.spawn(async move |this, cx| {
            // Create the new thread first so it appears in the sidebar immediately before streaming begins.
            let tid = match existing_tid {
                Some(id) => id,
                None => {
                    let ipc_create = ipc.clone();
                    let env_create = env_cfg.clone();
                    let hint_create = route_hint.clone();
                    let tunnels_create = tunnels.clone();
                    let create_req = match draft_wt_target {
                        DraftWorktreeTarget::Local => LocalIpcRequest::CreateThread {
                            title: initial_title,
                            worktree: active_project_path,
                            project_root: None,
                            worktree_branch: None,
                            managed_worktree: false,
                            create_worktree: false,
                            base_ref: None,
                            shared_in_ocean: false,
                        },
                        DraftWorktreeTarget::NewWorktree { base_ref } => {
                            LocalIpcRequest::CreateThread {
                                title: initial_title,
                                worktree: active_project_path.clone(),
                                project_root: active_project_path,
                                worktree_branch: custom_branch_opt,
                                managed_worktree: true,
                                create_worktree: true,
                                base_ref,
                                shared_in_ocean: false,
                            }
                        }
                        DraftWorktreeTarget::ExistingWorktree {
                            path,
                            branch,
                            managed,
                        } => LocalIpcRequest::CreateThread {
                            title: initial_title,
                            worktree: Some(path),
                            project_root: active_project_path,
                            worktree_branch: branch,
                            managed_worktree: managed,
                            create_worktree: false,
                            base_ref: None,
                            shared_in_ocean: false,
                        },
                    };
                    let create_res = cx
                        .background_executor()
                        .spawn(async move {
                            match ipc_create.call_env(
                                &env_create,
                                hint_create.as_deref(),
                                &create_req,
                                &tunnels_create,
                            )? {
                                (_, _, LocalIpcResponse::ThreadCreated(s)) => Ok(s),
                                (_, _, LocalIpcResponse::Error(e)) => Err(e.message),
                                (_, _, other) => Err(format!("Failed to create thread: {other:?}")),
                            }
                        })
                        .await;
                    match create_res {
                        Ok(created) => {
                            let new_id = created.id;
                            let is_wt = created.is_isolated_worktree();
                            let _ = this.update(cx, |app, cx| {
                                let still_on_draft = app.active_thread.is_none()
                                    && app.pending_draft_stream_id == Some(optimistic_tid);
                                if let Some(mut s) = app.active_streams.remove(&optimistic_tid) {
                                    s.thread_id = new_id;
                                    app.active_streams.insert(new_id, s);
                                }
                                if let Some(flag) = app.stream_cancels.remove(&optimistic_tid) {
                                    app.stream_cancels.insert(new_id, flag);
                                }
                                if app.generating_titles.remove(&optimistic_tid) {
                                    app.generating_titles.insert(new_id);
                                }
                                app.replace_thread_summary(created);
                                if still_on_draft {
                                    app.active_thread = Some(new_id);
                                    app.pending_draft_stream_id = None;
                                    app.draft_worktree_target = DraftWorktreeTarget::Local;
                                    for ev in &mut app.events {
                                        if let ThreadEvent::UserMessage { thread_id, .. } = ev
                                            && *thread_id == optimistic_tid
                                        {
                                            *thread_id = new_id;
                                        }
                                    }
                                    if is_wt {
                                        app.refresh_workspace_info(cx);
                                        app.refresh_worktrees(cx);
                                    }
                                }
                                cx.notify();
                            });
                            new_id
                        }
                        Err(err) => {
                            let _ = this.update(cx, |app, cx| {
                                app.active_streams.remove(&optimistic_tid);
                                app.stream_cancels.remove(&optimistic_tid);
                                app.generating_titles.remove(&optimistic_tid);
                                if app.pending_draft_stream_id == Some(optimistic_tid) {
                                    app.pending_draft_stream_id = None;
                                }
                                app.show_toast(err, true, cx);
                            });
                            return;
                        }
                    }
                }
            };

            let cancel_bg = cancel_flag.clone();
            let env_stream = env_cfg.clone();
            let hint_stream = route_hint.clone();
            let tunnels_stream = tunnels.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let (used_route, turn) = ipc.call_env_streaming(
                        &env_stream,
                        hint_stream.as_deref(),
                        &LocalIpcRequest::SendPromptStream {
                            thread_id: tid,
                            prompt,
                            images: attachments,
                            files: file_attachments,
                        },
                        cancel_bg,
                        &tunnels_stream,
                        |frame| {
                            if let LocalIpcResponse::StreamChunk { chunk, .. } = frame {
                                let _ = stream_tx.send(chunk);
                            }
                        },
                    )?;
                    let (_, _, events) = ipc.call_env(
                        &env_stream,
                        Some(used_route.as_str()),
                        &LocalIpcRequest::GetThreadEvents { thread_id: tid },
                        &tunnels_stream,
                    )?;
                    Ok::<_, String>((used_route, turn, events))
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                let final_title = app
                    .active_streams
                    .get_mut(&tid)
                    .and_then(|s| s.drain_and_advance().1);
                let cancelled = cancel_flag.load(Ordering::Relaxed);
                let is_current_stream = app
                    .stream_cancels
                    .get(&tid)
                    .is_some_and(|f| Arc::ptr_eq(f, &cancel_flag));
                if is_current_stream {
                    app.stream_cancels.remove(&tid);
                    app.active_streams.remove(&tid);
                }
                app.generating_titles.remove(&tid);
                if app.pending_draft_stream_id == Some(tid) {
                    app.pending_draft_stream_id = None;
                }
                let same_env = app.active_env_id == req_env_id;
                match outcome {
                    Ok((used_route, turn, events)) => {
                        if let Some(st) = app.env_states.get_mut(&req_env_id) {
                            st.active_route_id = Some(used_route);
                        }
                        if same_env {
                            if let Some(upd) = final_title {
                                app.replace_thread_summary_animated(upd, cx);
                            }
                            if let Some(t) = app.threads.iter_mut().find(|t| t.id == tid) {
                                t.updated_at = Utc::now();
                            }
                            if app.active_thread == Some(tid) {
                                app.unread_threads.remove(&tid);
                                if let LocalIpcResponse::ThreadEvents(ev) = events {
                                    app.events = ev;
                                    app.warm_image_cache_for_events();
                                    if app.auto_scroll_pinned {
                                        app.pending_scroll_to_bottom = true;
                                    }
                                }
                                app.sync_execution_dock_plan_completion();
                            } else if !cancelled {
                                app.unread_threads.insert(tid);
                            }
                        }
                        if let StreamCallOutcome::Completed(LocalIpcResponse::Error(err)) = turn {
                            app.show_toast(err.message, true, cx);
                        }
                        if same_env {
                            if app.side_panel_open && app.side_panel_tab == SidePanelTab::Changes {
                                app.refresh_git_changes(cx);
                            }
                            app.refresh_workspace_info(cx);
                            app.refresh_from_daemon(cx);
                        }
                    }
                    Err(err) if !cancelled => {
                        if same_env && app.active_thread == Some(tid) {
                            app.sync_execution_dock_plan_completion();
                        }
                        app.show_toast(err, true, cx);
                    }
                    Err(_) => {
                        if same_env && app.active_thread == Some(tid) {
                            app.sync_execution_dock_plan_completion();
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn active_provider(&self) -> Option<&ProviderProfile> {
        self.runtime_settings
            .providers
            .iter()
            .find(|p| p.id == self.runtime_settings.active_provider_id)
            .or_else(|| self.runtime_settings.providers.first())
    }

    fn key_placeholder_for(p: &ProviderProfile) -> String {
        if p.has_api_key {
            "Key saved locally (leave blank to keep current key)".into()
        } else {
            p.preset_id
                .as_deref()
                .and_then(find_provider_preset)
                .map(|pr| pr.api_key_placeholder)
                .unwrap_or_else(|| "sk-... (optional for local endpoints)".into())
        }
    }

    pub(super) fn new_provider_model_input(
        &self,
        initial: &str,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        let palette = self.theme();
        let initial_owned = initial.to_string();
        let input = cx.new(|cx| {
            let mut input = TextInput::new("Model ID (e.g. deepseek-reasoner, gpt-5)", cx);
            input.apply_theme(palette, cx);
            if !initial_owned.is_empty() {
                input.set_text_silent(initial_owned, cx);
            }
            input
        });
        cx.subscribe(&input, |this, _, _: &InputChangedEvent, cx| {
            this.schedule_provider_autosave(cx);
        })
        .detach();
        cx.subscribe(&input, |this, _, _: &InputSubmitEvent, cx| {
            this.commit_provider_edit_now(cx);
        })
        .detach();
        input
    }

    pub(super) fn new_provider_model_row(
        &mut self,
        initial: &str,
        protocol_override: Option<ProviderProtocol>,
        cx: &mut Context<Self>,
    ) -> ProviderModelDraft {
        let input = self.new_provider_model_input(initial, cx);
        let cleaned = protocol_override.filter(|p| {
            !p.is_acp()
                && !self.editing_provider_protocol.is_acp()
                && *p != self.editing_provider_protocol
        });
        ProviderModelDraft {
            input,
            protocol_override: cleaned,
        }
    }

    pub(super) fn set_provider_model_inputs(
        &mut self,
        models: &[String],
        overrides: &std::collections::BTreeMap<String, ProviderProtocol>,
        cx: &mut Context<Self>,
    ) {
        self.open_model_protocol_row = None;
        self.provider_model_inputs = models
            .iter()
            .map(|m| {
                let ov = overrides.get(m).copied();
                self.new_provider_model_row(m, ov, cx)
            })
            .collect();
    }

    pub(super) fn current_form_models(&self, cx: &App) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for row in &self.provider_model_inputs {
            let trimmed = row.input.read(cx).text().trim().to_string();
            if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
                out.push(trimmed);
            }
        }
        out
    }

    pub(super) fn current_form_model_protocols(
        &self,
        cx: &App,
    ) -> std::collections::BTreeMap<String, ProviderProtocol> {
        let mut out = std::collections::BTreeMap::new();
        if self.editing_provider_protocol.is_acp() {
            return out;
        }
        for row in &self.provider_model_inputs {
            let trimmed = row.input.read(cx).text().trim().to_string();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(proto) = row
                .protocol_override
                .filter(|p| !p.is_acp() && *p != self.editing_provider_protocol)
            {
                out.entry(trimmed).or_insert(proto);
            }
        }
        out
    }

    pub(super) fn toggle_model_protocol_picker(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.open_model_protocol_row == Some(idx) {
            self.open_model_protocol_row = None;
        } else {
            self.open_model_protocol_row = Some(idx);
        }
        cx.notify();
    }

    pub(super) fn set_provider_model_protocol(
        &mut self,
        idx: usize,
        proto: Option<ProviderProtocol>,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.provider_model_inputs.get_mut(idx) {
            row.protocol_override =
                proto.filter(|p| !p.is_acp() && *p != self.editing_provider_protocol);
        }
        self.open_model_protocol_row = None;
        if self.expanded_provider_id.is_some() && self.editing_provider_id.is_some() {
            self.commit_provider_edit_now(cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn add_provider_model_row(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let row = self.new_provider_model_row("", None, cx);
        let fh = row.input.focus_handle(cx);
        self.provider_model_inputs.push(row);
        self.open_model_protocol_row = None;
        w.focus(&fh, cx);
        cx.notify();
    }

    pub(super) fn remove_provider_model_row(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.provider_model_inputs.len() {
            self.provider_model_inputs.remove(idx);
            self.open_model_protocol_row = None;
            if self.expanded_provider_id.is_some() && self.editing_provider_id.is_some() {
                self.commit_provider_edit_now(cx);
            } else {
                cx.notify();
            }
        }
    }

    pub(super) fn schedule_provider_autosave(&mut self, cx: &mut Context<Self>) {
        if self.expanded_provider_id.is_none() || self.editing_provider_id.is_none() {
            return;
        }
        self.provider_autosave_dirty = true;
        self.provider_autosave_seq = self.provider_autosave_seq.wrapping_add(1);
        let seq = self.provider_autosave_seq;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(450))
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.provider_autosave_seq == seq && app.provider_autosave_dirty {
                    app.commit_provider_edit_now(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn commit_provider_edit_now(&mut self, cx: &mut Context<Self>) {
        let Some(editing_id) = self.editing_provider_id.clone() else {
            return;
        };
        if self.expanded_provider_id.as_deref() != Some(editing_id.as_str()) {
            return;
        }
        self.provider_autosave_dirty = false;
        self.provider_autosave_seq = self.provider_autosave_seq.wrapping_add(1);
        let has_new_key = !self.api_key_input.read(cx).text().trim().is_empty();
        let req = match self.build_provider_upsert_request_checked(false, cx) {
            Ok((_, req)) => req,
            Err(err) => {
                self.provider_autosave_state = ProviderAutosaveState::Error(err);
                cx.notify();
                return;
            }
        };
        self.provider_autosave_state = ProviderAutosaveState::Saving;
        self.ensure_anim_loop(cx);
        cx.notify();

        let target_env = self.settings_target_env_id.clone();
        let target_env_cb = target_env.clone();
        let editing_id_cb = editing_id.clone();
        self.spawn_env_ipc(
            target_env,
            req,
            move |app, res, cx| {
                let ok = matches!(res, Ok(LocalIpcResponse::RuntimeSettings(_)));
                let err_msg = match &res {
                    Ok(LocalIpcResponse::Error(e)) => Some(e.message.clone()),
                    Err(e) => Some(e.clone()),
                    _ => None,
                };
                app.apply_env_runtime_ipc_result(&target_env_cb, res, None, false, cx);
                if app.settings_target_env_id == target_env_cb
                    && app.editing_provider_id.as_deref() == Some(editing_id_cb.as_str())
                {
                    if ok {
                        if has_new_key {
                            app.editing_provider_has_key = true;
                        }
                        app.provider_autosave_state = ProviderAutosaveState::Saved;
                    } else if let Some(msg) = err_msg {
                        app.provider_autosave_state = ProviderAutosaveState::Error(msg);
                    }
                    cx.notify();
                }
            },
            cx,
        );
    }

    pub(super) fn collapse_provider_editors(&mut self, cx: &mut Context<Self>) {
        if self.provider_autosave_dirty
            && self.expanded_provider_id.is_some()
            && self.editing_provider_id.is_some()
        {
            self.commit_provider_edit_now(cx);
        }
        self.expanded_provider_id = None;
        self.provider_add_open = false;
        self.provider_preset_selected = false;
        self.fetching_provider_models = false;
        self.fetch_models_error = None;
        self.open_model_protocol_row = None;
        self.provider_autosave_dirty = false;
        self.provider_autosave_state = ProviderAutosaveState::Idle;
        self.api_key_input
            .update(cx, |i, cx| i.set_text_silent(String::new(), cx));
        self.close_fetch_models_modal(cx);
    }

    pub(super) fn close_fetch_models_modal(&mut self, cx: &mut Context<Self>) {
        self.fetch_models_modal_open = false;
        self.pending_focus_fetch_search = false;
        self.fetch_models_candidates.clear();
        self.fetch_models_picked.clear();
        self.fetch_models_search_query.clear();
        self.fetch_models_import_protocol = None;
        self.fetch_models_search_input
            .update(cx, |i, cx| i.set_text_silent(String::new(), cx));
        cx.notify();
    }

    pub(super) fn toggle_expand_provider(
        &mut self,
        p: &ProviderProfile,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.expanded_provider_id.as_deref() == Some(p.id.as_str()) {
            self.collapse_provider_editors(cx);
            return;
        }
        if self.provider_autosave_dirty
            && self.expanded_provider_id.is_some()
            && self.editing_provider_id.is_some()
        {
            self.commit_provider_edit_now(cx);
        }
        self.provider_add_open = false;
        self.provider_preset_selected = false;
        self.fetch_models_error = None;
        self.open_model_protocol_row = None;
        self.provider_autosave_dirty = false;
        self.provider_autosave_state = ProviderAutosaveState::Idle;
        self.close_fetch_models_modal(cx);
        self.load_provider_into_form(p, w, cx);
        self.expanded_provider_id = Some(p.id.clone());
        cx.notify();
    }

    pub(super) fn open_inline_add_provider(&mut self, cx: &mut Context<Self>) {
        if self.provider_autosave_dirty
            && self.expanded_provider_id.is_some()
            && self.editing_provider_id.is_some()
        {
            self.commit_provider_edit_now(cx);
        }
        self.expanded_provider_id = None;
        self.editing_provider_id = None;
        self.editing_provider_preset_id = None;
        self.editing_provider_has_key = false;
        self.provider_add_open = true;
        self.provider_add_mode = ProviderAddMode::Preset;
        self.provider_preset_selected = false;
        self.fetch_models_error = None;
        self.open_model_protocol_row = None;
        self.provider_autosave_dirty = false;
        self.provider_autosave_state = ProviderAutosaveState::Idle;
        self.close_fetch_models_modal(cx);
        cx.notify();
    }

    pub(super) fn set_provider_add_mode(
        &mut self,
        mode: ProviderAddMode,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.provider_add_mode = mode;
        self.fetch_models_error = None;
        match mode {
            ProviderAddMode::Preset => {
                self.provider_preset_selected = false;
                cx.notify();
            }
            ProviderAddMode::Custom => {
                self.start_custom_provider_form(w, cx);
            }
        }
    }

    pub(super) fn load_provider_into_form_silent(
        &mut self,
        p: &ProviderProfile,
        cx: &mut Context<Self>,
    ) {
        if self.expanded_provider_id.is_some() || self.provider_add_open {
            return;
        }
        self.editing_provider_id = Some(p.id.clone());
        self.editing_provider_protocol = p.protocol;
        self.editing_provider_preset_id = p.preset_id.clone();
        self.editing_provider_has_key = p.has_api_key;
        self.provider_name_input
            .update(cx, |i, cx| i.set_text_silent(p.name.clone(), cx));
        self.base_url_input
            .update(cx, |i, cx| i.set_text_silent(p.base_url.clone(), cx));
        self.set_provider_model_inputs(&p.models, &p.model_protocols, cx);
        let cw_text = p.context_window.map(|w| w.to_string()).unwrap_or_default();
        self.context_window_input
            .update(cx, |i, cx| i.set_text_silent(cw_text, cx));
        let mo_text = p
            .max_output_tokens
            .map(|m| m.to_string())
            .unwrap_or_default();
        self.max_output_tokens_input
            .update(cx, |i, cx| i.set_text_silent(mo_text, cx));
        let acp_cmd = p.acp_command.clone().unwrap_or_default();
        self.acp_command_input
            .update(cx, |i, cx| i.set_text_silent(acp_cmd, cx));
        let acp_args_text = p.acp_args.join(" ");
        self.acp_args_input
            .update(cx, |i, cx| i.set_text_silent(acp_args_text, cx));
        let ph = Self::key_placeholder_for(p);
        self.api_key_input.update(cx, |i, cx| {
            i.set_text_silent(String::new(), cx);
            i.set_placeholder(ph, cx);
        });
    }

    pub(super) fn load_provider_into_form(
        &mut self,
        p: &ProviderProfile,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_provider_id = Some(p.id.clone());
        self.editing_provider_protocol = p.protocol;
        self.editing_provider_preset_id = p.preset_id.clone();
        self.editing_provider_has_key = p.has_api_key;
        self.fetch_models_error = None;
        self.provider_name_input
            .update(cx, |i, cx| i.set_text(p.name.clone(), w, cx));
        self.base_url_input
            .update(cx, |i, cx| i.set_text(p.base_url.clone(), w, cx));
        self.set_provider_model_inputs(&p.models, &p.model_protocols, cx);
        let cw_text = p.context_window.map(|w| w.to_string()).unwrap_or_default();
        self.context_window_input
            .update(cx, |i, cx| i.set_text(cw_text, w, cx));
        let mo_text = p
            .max_output_tokens
            .map(|m| m.to_string())
            .unwrap_or_default();
        self.max_output_tokens_input
            .update(cx, |i, cx| i.set_text(mo_text, w, cx));
        let acp_cmd = p.acp_command.clone().unwrap_or_default();
        self.acp_command_input
            .update(cx, |i, cx| i.set_text(acp_cmd, w, cx));
        let acp_args_text = p.acp_args.join(" ");
        self.acp_args_input
            .update(cx, |i, cx| i.set_text(acp_args_text, w, cx));
        let ph = Self::key_placeholder_for(p);
        self.api_key_input.update(cx, |i, cx| {
            i.clear(w, cx);
            i.set_placeholder(ph, cx);
        });
        cx.notify();
    }

    pub(super) fn select_provider_preset(
        &mut self,
        preset: &ProviderPreset,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_rt = self.settings_target_runtime();
        if let Some(existing) = target_rt
            .providers
            .iter()
            .find(|p| p.preset_id.as_deref() == Some(preset.id.as_str()) || p.id == preset.id)
            .cloned()
        {
            self.provider_add_open = false;
            self.provider_preset_selected = false;
            self.load_provider_into_form(&existing, w, cx);
            self.expanded_provider_id = Some(existing.id.clone());
            cx.notify();
            return;
        }
        self.expanded_provider_id = None;
        self.editing_provider_id = None;
        self.editing_provider_protocol = preset.protocol;
        self.editing_provider_preset_id = Some(preset.id.clone());
        self.editing_provider_has_key = false;
        self.provider_add_open = true;
        self.provider_add_mode = ProviderAddMode::Preset;
        self.provider_preset_selected = true;
        self.fetch_models_error = None;
        self.provider_name_input
            .update(cx, |i, cx| i.set_text(preset.name.clone(), w, cx));
        self.base_url_input
            .update(cx, |i, cx| i.set_text(preset.base_url.clone(), w, cx));
        let empty_overrides = std::collections::BTreeMap::new();
        self.set_provider_model_inputs(&preset.default_models, &empty_overrides, cx);
        self.api_key_input.update(cx, |i, cx| {
            i.clear(w, cx);
            i.set_placeholder(preset.api_key_placeholder.clone(), cx);
        });
        self.context_window_input.update(cx, |i, cx| i.clear(w, cx));
        self.max_output_tokens_input
            .update(cx, |i, cx| i.clear(w, cx));
        let acp_cmd = preset.acp_command.clone().unwrap_or_default();
        self.acp_command_input
            .update(cx, |i, cx| i.set_text(acp_cmd, w, cx));
        let acp_args = preset.acp_args.join(" ");
        self.acp_args_input
            .update(cx, |i, cx| i.set_text(acp_args, w, cx));
        if preset.protocol.is_acp() {
            w.focus(&self.acp_command_input.focus_handle(cx), cx);
        } else if preset.requires_api_key {
            w.focus(&self.api_key_input.focus_handle(cx), cx);
        } else {
            w.focus(&self.base_url_input.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub(super) fn start_custom_provider_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.expanded_provider_id = None;
        self.editing_provider_id = None;
        self.editing_provider_protocol = ProviderProtocol::OpenAiCompatible;
        self.editing_provider_preset_id = None;
        self.editing_provider_has_key = false;
        self.provider_add_open = true;
        self.provider_add_mode = ProviderAddMode::Custom;
        self.provider_preset_selected = false;
        self.fetch_models_error = None;
        self.open_model_protocol_row = None;
        self.provider_model_inputs = vec![self.new_provider_model_row("", None, cx)];
        for (input, ph) in [
            (
                &self.provider_name_input,
                "e.g. Company Gateway, Local SGLang, My Proxy",
            ),
            (&self.base_url_input, "https://api.example.com/v1"),
            (&self.api_key_input, "sk-... (optional for local endpoints)"),
            (&self.context_window_input, "Auto (e.g. 1M, 200k, 1048576)"),
            (&self.max_output_tokens_input, "Auto (e.g. 65536, 16k)"),
            (
                &self.acp_command_input,
                "e.g. opencode, agy, pi-acp, codex-acp, claude-code-acp",
            ),
            (
                &self.acp_args_input,
                "Optional args (e.g. acp or -y @agentclientprotocol/codex-acp)",
            ),
        ] {
            input.update(cx, |i, cx| {
                i.clear(w, cx);
                i.set_placeholder(ph, cx);
            });
        }
        w.focus(&self.provider_name_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn set_editing_provider_protocol(
        &mut self,
        protocol: ProviderProtocol,
        cx: &mut Context<Self>,
    ) {
        self.editing_provider_protocol = protocol;
        self.open_model_protocol_row = None;
        for row in &mut self.provider_model_inputs {
            if protocol.is_acp() || row.protocol_override == Some(protocol) {
                row.protocol_override = None;
            }
        }
        let ph = match protocol {
            ProviderProtocol::OpenAiCompatible | ProviderProtocol::OpenAiResponses => {
                "https://api.example.com/v1"
            }
            ProviderProtocol::Anthropic => "https://api.anthropic.com/v1",
            ProviderProtocol::Acp => "acp://agent",
        };
        self.base_url_input
            .update(cx, |i, cx| i.set_placeholder(ph, cx));
        if protocol.is_acp() && self.current_form_models(cx).is_empty() {
            self.provider_model_inputs = vec![self.new_provider_model_row("default", None, cx)];
        }
        if self.expanded_provider_id.is_some() && self.editing_provider_id.is_some() {
            self.commit_provider_edit_now(cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn fetch_provider_models_for_form(&mut self, cx: &mut Context<Self>) {
        if self.fetching_provider_models {
            return;
        }
        self.fetch_models_error = None;
        let is_acp = self.editing_provider_protocol.is_acp();
        let acp_cmd = self.acp_command_input.read(cx).text().trim().to_string();
        let acp_args = dive_proto::split_cli_args(self.acp_args_input.read(cx).text().trim());
        let base_url = self.base_url_input.read(cx).text().trim().to_string();
        if is_acp && acp_cmd.is_empty() {
            let msg = "Enter an ACP Command before probing.".to_string();
            self.fetch_models_error = Some(msg.clone());
            self.show_toast(msg, true, cx);
            return;
        }
        if !is_acp && base_url.is_empty() {
            let msg = "Enter a Base URL before fetching models.".to_string();
            self.fetch_models_error = Some(msg.clone());
            self.show_toast(msg, true, cx);
            return;
        }
        let api_key =
            Some(self.api_key_input.read(cx).text().trim().to_string()).filter(|s| !s.is_empty());
        let req = LocalIpcRequest::FetchProviderModels {
            provider_id: self.editing_provider_id.clone(),
            protocol: self.editing_provider_protocol,
            base_url,
            api_key,
            acp_command: is_acp.then_some(acp_cmd),
            acp_args: if is_acp { acp_args } else { Vec::new() },
            acp_env: std::collections::BTreeMap::new(),
        };
        self.fetching_provider_models = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        let target_env_id = self.settings_target_env_id.clone();
        self.spawn_env_ipc(
            target_env_id,
            req,
            |app, res, cx| {
                app.fetching_provider_models = false;
                match res {
                    Ok(LocalIpcResponse::ProviderModels(models)) if models.is_empty() => {
                        let msg =
                            "The provider listed no models. Add model IDs manually below.".to_string();
                        app.fetch_models_error = Some(msg.clone());
                        app.show_toast(msg, false, cx);
                    }
                    Ok(LocalIpcResponse::ProviderModels(models)) => {
                        let existing: HashSet<String> =
                            app.current_form_models(cx).into_iter().collect();
                        let new_only: Vec<&String> =
                            models.iter().filter(|m| !existing.contains(*m)).collect();
                        let initial_picked: HashSet<String> = if new_only.len() <= 8 {
                            new_only.into_iter().cloned().collect()
                        } else {
                            HashSet::new()
                        };
                        app.fetch_models_candidates = models;
                        app.fetch_models_picked = initial_picked;
                        app.fetch_models_search_query.clear();
                        app.fetch_models_search_input
                            .update(cx, |i, cx| i.set_text_silent(String::new(), cx));
                        app.fetch_models_error = None;
                        app.fetch_models_modal_open = true;
                        app.pending_focus_fetch_search = true;
                        cx.notify();
                    }
                    Ok(LocalIpcResponse::Error(e)) => {
                        let msg = format!("Model discovery failed: {}", e.message);
                        app.fetch_models_error = Some(msg.clone());
                        app.show_toast(msg, true, cx);
                    }
                    Err(e) => {
                        let msg = format!("Model discovery failed: {e}");
                        app.fetch_models_error = Some(msg.clone());
                        app.show_toast(msg, true, cx);
                    }
                    _ => cx.notify(),
                }
            },
            cx,
        );
    }

    pub(super) fn filtered_fetch_model_candidates(&self) -> Vec<String> {
        let q = self.fetch_models_search_query.trim().to_lowercase();
        if q.is_empty() {
            self.fetch_models_candidates.clone()
        } else {
            self.fetch_models_candidates
                .iter()
                .filter(|m| m.to_lowercase().contains(&q))
                .cloned()
                .collect()
        }
    }

    pub(super) fn toggle_fetch_model_candidate(&mut self, model: String, cx: &mut Context<Self>) {
        if !self.fetch_models_picked.remove(&model) {
            self.fetch_models_picked.insert(model);
        }
        cx.notify();
    }

    pub(super) fn toggle_select_all_visible_fetch_models(&mut self, cx: &mut Context<Self>) {
        let visible = self.filtered_fetch_model_candidates();
        if visible.is_empty() {
            return;
        }
        let all_picked = visible
            .iter()
            .all(|m| self.fetch_models_picked.contains(m));
        if all_picked {
            for m in &visible {
                self.fetch_models_picked.remove(m);
            }
        } else {
            for m in visible {
                self.fetch_models_picked.insert(m);
            }
        }
        cx.notify();
    }

    pub(super) fn adopt_picked_fetched_models(&mut self, cx: &mut Context<Self>) {
        if self.fetch_models_picked.is_empty() {
            self.close_fetch_models_modal(cx);
            return;
        }
        let mut overrides = self.current_form_model_protocols(cx);
        let import_proto = self.fetch_models_import_protocol.filter(|p| {
            !p.is_acp()
                && !self.editing_provider_protocol.is_acp()
                && *p != self.editing_provider_protocol
        });
        let mut kept: Vec<String> = self
            .current_form_models(cx)
            .into_iter()
            .filter(|m| m != "local-model")
            .collect();
        let mut seen: HashSet<String> = kept.iter().cloned().collect();
        let mut added_count = 0usize;
        for candidate in &self.fetch_models_candidates {
            if self.fetch_models_picked.contains(candidate) && seen.insert(candidate.clone()) {
                kept.push(candidate.clone());
                if let Some(proto) = import_proto {
                    overrides.insert(candidate.clone(), proto);
                }
                added_count += 1;
            }
        }
        self.set_provider_model_inputs(&kept, &overrides, cx);
        self.close_fetch_models_modal(cx);
        if added_count > 0 {
            if self.expanded_provider_id.is_some() && self.editing_provider_id.is_some() {
                self.commit_provider_edit_now(cx);
                self.show_toast(
                    format!(
                        "Added {added_count} model{}.",
                        if added_count == 1 { "" } else { "s" }
                    ),
                    false,
                    cx,
                );
            } else {
                self.show_toast(
                    format!(
                        "Added {added_count} model{}.",
                        if added_count == 1 { "" } else { "s" }
                    ),
                    false,
                    cx,
                );
            }
        }
    }

    pub(super) fn toggle_composer_popover(
        &mut self,
        target: ComposerPopover,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu = None;
        self.effort_slider_dragging = false;
        if self.composer_popover == Some(target) {
            self.composer_popover = None;
            self.popover_opened_at = None;
            self.focus_prompt(w, cx);
        } else {
            self.composer_popover = Some(target);
            self.popover_opened_at = Some(Instant::now());
            if target == ComposerPopover::ProviderModel {
                self.model_search_query.clear();
                self.model_search_input
                    .update(cx, |i, cx| i.set_text("", w, cx));
                self.model_picker_idx = 0;
                self.model_picker_tab = if self.favorite_model_count() > 0
                    && self.appearance.is_favorite_model(
                        &self.runtime_settings.active_provider_id,
                        &self.runtime_settings.active_model,
                    ) {
                    ModelPickerTab::Favorites
                } else {
                    ModelPickerTab::Provider(self.runtime_settings.active_provider_id.clone())
                };
                w.focus(&self.model_search_input.focus_handle(cx), cx);
            } else if target == ComposerPopover::Worktree {
                self.refresh_worktrees(cx);
            }
            self.ensure_anim_loop(cx);
        }
        cx.notify();
    }

    pub(super) fn favorite_model_count(&self) -> usize {
        self.runtime_settings
            .providers
            .iter()
            .flat_map(|p| p.models.iter().map(move |m| (p.id.as_str(), m.as_str())))
            .filter(|(pid, m)| self.appearance.is_favorite_model(pid, m))
            .count()
    }

    pub(super) fn filtered_picker_models(&self) -> Vec<(String, String, String)> {
        let q = self.model_search_query.trim().to_ascii_lowercase();
        let mut prefix = Vec::new();
        let mut rest = Vec::new();
        for p in &self.runtime_settings.providers {
            if q.is_empty() {
                match &self.model_picker_tab {
                    ModelPickerTab::Provider(pid) if pid != &p.id => continue,
                    _ => {}
                }
            }
            for m in &p.models {
                if q.is_empty()
                    && matches!(self.model_picker_tab, ModelPickerTab::Favorites)
                    && !self.appearance.is_favorite_model(&p.id, m)
                {
                    continue;
                }
                if q.is_empty() {
                    prefix.push((p.id.clone(), p.name.clone(), m.clone()));
                    continue;
                }
                let ml = m.to_ascii_lowercase();
                let pl = p.name.to_ascii_lowercase();
                if ml.starts_with(&q) {
                    prefix.push((p.id.clone(), p.name.clone(), m.clone()));
                } else if ml.contains(&q) || pl.contains(&q) {
                    rest.push((p.id.clone(), p.name.clone(), m.clone()));
                }
            }
        }
        prefix.extend(rest);
        prefix
    }

    pub(super) fn toggle_favorite_model(
        &mut self,
        provider_id: String,
        model: String,
        cx: &mut Context<Self>,
    ) {
        self.appearance.toggle_favorite_model(&provider_id, &model);
        cx.notify();
    }

    pub(super) fn handle_model_picker_nav(&mut self, key: InputNavKey, cx: &mut Context<Self>) {
        if self.composer_popover != Some(ComposerPopover::ProviderModel) {
            return;
        }
        let len = self.filtered_picker_models().len();
        if len == 0 {
            return;
        }
        match key {
            InputNavKey::Up => {
                self.model_picker_idx = if self.model_picker_idx == 0 {
                    len - 1
                } else {
                    self.model_picker_idx - 1
                };
                cx.notify();
            }
            InputNavKey::Down => {
                self.model_picker_idx = (self.model_picker_idx + 1) % len;
                cx.notify();
            }
            InputNavKey::Tab => {
                self.model_picker_idx = (self.model_picker_idx + 1) % len;
                cx.notify();
            }
        }
    }

    pub(super) fn accept_model_picker_selection(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let items = self.filtered_picker_models();
        let idx = self.model_picker_idx.min(items.len().saturating_sub(1));
        if let Some((pid, _, model)) = items.get(idx).cloned() {
            self.select_provider(pid, Some(model), true, cx);
            self.focus_prompt(w, cx);
        }
    }

    pub(super) fn set_effort_from_slider_x(&mut self, x_px: f32, cx: &mut Context<Self>) {
        let Some((left, width)) = self.effort_slider_bounds.lock().ok().and_then(|g| *g) else {
            return;
        };
        if width <= 1.0 {
            return;
        }
        let ratio = ((x_px - left) / width).clamp(0.0, 1.0);
        let idx = (ratio * (ReasoningEffort::ALL.len() - 1) as f32).round() as usize;
        let next = ReasoningEffort::ALL[idx.min(ReasoningEffort::ALL.len() - 1)];
        if next != self.runtime_settings.reasoning_effort {
            self.set_reasoning_effort(next, false, cx);
        }
    }

    pub(super) fn select_provider(
        &mut self,
        provider_id: String,
        model: Option<String>,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        self.spawn_runtime_ipc(
            LocalIpcRequest::SelectProvider { provider_id, model },
            None,
            close_popover,
            cx,
        );
    }

    pub(super) fn select_provider_for_settings(
        &mut self,
        provider_id: String,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target_env = self.settings_target_env_id.clone();
        self.spawn_env_runtime_ipc(
            target_env,
            LocalIpcRequest::SelectProvider { provider_id, model },
            None,
            false,
            cx,
        );
    }

    pub(super) fn set_reasoning_effort(
        &mut self,
        effort: ReasoningEffort,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        self.runtime_settings.reasoning_effort = effort;
        cx.notify();
        self.spawn_runtime_ipc(
            LocalIpcRequest::SetReasoningEffort { effort },
            None,
            close_popover,
            cx,
        );
    }

    pub(super) fn set_reasoning_effort_for_settings(
        &mut self,
        effort: ReasoningEffort,
        cx: &mut Context<Self>,
    ) {
        let target_env = self.settings_target_env_id.clone();
        if target_env == self.active_env_id {
            self.runtime_settings.reasoning_effort = effort;
        }
        if let Some(rt) = self
            .env_states
            .get_mut(&target_env)
            .and_then(|s| s.runtime_settings.as_mut())
        {
            rt.reasoning_effort = effort;
        }
        cx.notify();
        self.spawn_env_runtime_ipc(
            target_env,
            LocalIpcRequest::SetReasoningEffort { effort },
            None,
            false,
            cx,
        );
    }

    pub(super) fn set_sandbox_mode(
        &mut self,
        mode: SandboxMode,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        let notice = (mode == SandboxMode::FullAccess).then(|| {
            "Sandbox set to Full Access — unrestricted host files & commands enabled.".into()
        });
        self.spawn_runtime_ipc(
            LocalIpcRequest::SetSandboxMode { mode },
            notice,
            close_popover,
            cx,
        );
    }

    pub(super) fn set_sandbox_mode_for_settings(
        &mut self,
        mode: SandboxMode,
        cx: &mut Context<Self>,
    ) {
        let target_env = self.settings_target_env_id.clone();
        let env_label = self.env_display_name(&target_env);
        let notice = (mode == SandboxMode::FullAccess).then(|| {
            format!("Sandbox on {env_label} set to Full Access — unrestricted host files & commands enabled.")
        });
        self.spawn_env_runtime_ipc(
            target_env,
            LocalIpcRequest::SetSandboxMode { mode },
            notice,
            false,
            cx,
        );
    }

    pub(super) fn build_provider_upsert_request_checked(
        &self,
        make_active: bool,
        cx: &Context<Self>,
    ) -> Result<(String, LocalIpcRequest), String> {
        let name = self.provider_name_input.read(cx).text().trim().to_string();
        let base_url = self.base_url_input.read(cx).text().trim().to_string();
        let api_key =
            Some(self.api_key_input.read(cx).text().trim().to_string()).filter(|s| !s.is_empty());
        let mut models = self.current_form_models(cx);
        let is_acp = self.editing_provider_protocol.is_acp();
        let acp_cmd = self.acp_command_input.read(cx).text().trim().to_string();
        let acp_args = dive_proto::split_cli_args(self.acp_args_input.read(cx).text().trim());
        if is_acp {
            if name.is_empty() || acp_cmd.is_empty() {
                return Err("Provider name and ACP Command are required.".to_string());
            }
            if models.is_empty() {
                models.push("default".to_string());
            }
        } else if name.is_empty() || base_url.is_empty() || models.is_empty() {
            return Err(
                "Provider name, Base URL, and at least one model are required.".to_string(),
            );
        }
        let effective_base_url = if is_acp {
            format!("acp://{acp_cmd}")
        } else {
            base_url
        };
        let cw_raw = self.context_window_input.read(cx).text().trim().to_string();
        let context_window = if is_acp || cw_raw.is_empty() {
            None
        } else {
            let Some(val) = dive_proto::parse_token_count_shorthand(&cw_raw) else {
                return Err(format!(
                    "Invalid Context Window \"{cw_raw}\" (use e.g. 1M, 200k, or 1048576)."
                ));
            };
            if val < 1024 {
                return Err("Context Window must be at least 1024 tokens.".to_string());
            }
            Some(val)
        };
        let mo_raw = self
            .max_output_tokens_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        let max_output_tokens = if is_acp || mo_raw.is_empty() {
            None
        } else {
            let Some(val) = dive_proto::parse_token_count_shorthand(&mo_raw)
                .and_then(|n| u32::try_from(n).ok())
            else {
                return Err(format!(
                    "Invalid Max Output Tokens \"{mo_raw}\" (use e.g. 65536 or 16k)."
                ));
            };
            Some(val)
        };
        let toast_name = name.clone();
        let model_protocols = if is_acp {
            std::collections::BTreeMap::new()
        } else {
            self.current_form_model_protocols(cx)
        };
        let req = LocalIpcRequest::UpsertProvider {
            id: self.editing_provider_id.clone().unwrap_or_default(),
            name,
            protocol: self.editing_provider_protocol,
            base_url: effective_base_url,
            api_key: if is_acp { None } else { api_key },
            models,
            model_protocols,
            preset_id: self.editing_provider_preset_id.clone(),
            context_window,
            max_output_tokens,
            acp_command: is_acp.then_some(acp_cmd),
            acp_args: if is_acp { acp_args } else { Vec::new() },
            acp_env: std::collections::BTreeMap::new(),
            make_active,
        };
        Ok((toast_name, req))
    }

    pub(super) fn build_provider_upsert_request(
        &mut self,
        make_active: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(String, LocalIpcRequest)> {
        match self.build_provider_upsert_request_checked(make_active, cx) {
            Ok((toast_name, req)) => {
                self.api_key_input.update(cx, |i, cx| i.clear(w, cx));
                Some((toast_name, req))
            }
            Err(err) => {
                self.show_toast(err, true, cx);
                None
            }
        }
    }

    pub(super) fn save_provider_form(
        &mut self,
        make_active: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((toast_name, req)) = self.build_provider_upsert_request(make_active, w, cx) else {
            return;
        };
        let target_env = self.settings_target_env_id.clone();
        let env_label = self.env_display_name(&target_env);
        let target_env_cb = target_env.clone();
        let msg = if make_active {
            format!("Saved provider \"{toast_name}\" on {env_label} and set active.")
        } else {
            format!("Saved provider \"{toast_name}\" on {env_label}.")
        };
        self.spawn_env_ipc(
            target_env,
            req,
            move |app, res, cx| {
                let ok = matches!(res, Ok(LocalIpcResponse::RuntimeSettings(_)));
                app.apply_env_runtime_ipc_result(
                    &target_env_cb,
                    res,
                    Some(msg.clone()),
                    false,
                    cx,
                );
                if ok && app.settings_target_env_id == target_env_cb {
                    app.collapse_provider_editors(cx);
                    if let Some(active) = app.settings_target_active_provider() {
                        app.load_provider_into_form_silent(&active, cx);
                    }
                }
            },
            cx,
        );
    }

    pub(super) fn delete_provider(&mut self, id: String, cx: &mut Context<Self>) {
        let deleted = id.clone();
        let target_env = self.settings_target_env_id.clone();
        let env_label = self.env_display_name(&target_env);
        let target_env_cb = target_env.clone();
        self.spawn_env_ipc(
            target_env,
            LocalIpcRequest::DeleteProvider { id },
            move |app, res, cx| {
                app.apply_env_runtime_ipc_result(
                    &target_env_cb,
                    res,
                    Some(format!("Removed provider from {env_label}.")),
                    false,
                    cx,
                );
                if app.settings_target_env_id == target_env_cb
                    && (app.editing_provider_id.as_deref() == Some(deleted.as_str())
                        || app.expanded_provider_id.as_deref() == Some(deleted.as_str()))
                {
                    app.collapse_provider_editors(cx);
                    if let Some(active) = app.settings_target_active_provider() {
                        app.load_provider_into_form_silent(&active, cx);
                    }
                }
            },
            cx,
        );
    }

    pub(super) fn grant_peer_role(
        &mut self,
        role: RolePreset,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let peer_hex = self.peer_input.read(cx).text().trim().to_string();
        if peer_hex.is_empty() {
            self.show_toast("Paste a peer WhaleId first.", true, cx);
            return;
        }
        self.peer_input.update(cx, |i, cx| i.clear(w, cx));
        let target_env = self.settings_target_env_id.clone();
        let target_cb = target_env.clone();
        self.spawn_env_ipc(
            target_env,
            LocalIpcRequest::GrantPeer {
                peer: WhaleId(peer_hex),
                role,
                allowed_repos: vec![],
                require_host_approval: true,
            },
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::Ok) => {
                    app.show_toast(format!("Granted {role:?} access."), false, cx);
                    app.sync_environment(target_cb, cx);
                }
                Ok(LocalIpcResponse::Error(e)) => app.show_toast(e.message, true, cx),
                Err(e) => app.show_toast(e, true, cx),
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn revoke_peer(&mut self, peer: WhaleId, cx: &mut Context<Self>) {
        let target_env = self.settings_target_env_id.clone();
        let target_cb = target_env.clone();
        self.spawn_env_ipc(
            target_env,
            LocalIpcRequest::RevokePeer { peer },
            move |app, _, cx| {
                app.show_toast("Revoked peer capability grant.", false, cx);
                app.sync_environment(target_cb, cx);
            },
            cx,
        );
    }

    pub(super) fn decide_approval(
        &mut self,
        approval_id: uuid::Uuid,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let target_env = self.settings_target_env_id.clone();
        let target_cb = target_env.clone();
        self.spawn_env_ipc(
            target_env,
            LocalIpcRequest::DecideApproval {
                approval_id,
                decision,
            },
            move |app, _, cx| app.sync_environment(target_cb, cx),
            cx,
        );
    }

    pub(super) fn unpin_auto_scroll(&mut self) {
        self.auto_scroll_pinned = false;
        self.pending_scroll_to_bottom = false;
    }

    pub(super) fn is_item_expanded(&self, idx: usize) -> bool {
        if self.expand_reasoning_by_default {
            !self.expanded_items.contains(&idx)
        } else {
            self.expanded_items.contains(&idx)
        }
    }

    pub(super) fn toggle_item_expanded(&mut self, idx: usize, cx: &mut Context<Self>) {
        // Expanding a conversation item must unpin bottom auto-scroll so the newly revealed
        // content grows downward from the clicked header instead of snapping to the bottom
        // and appearing to expand upward.
        if toggle_disclosure_key(&mut self.expanded_items, idx) {
            self.unpin_auto_scroll();
        }
        cx.notify();
    }

    pub(super) fn toggle_reasoning_expanded(&mut self, idx: usize, cx: &mut Context<Self>) {
        toggle_disclosure_key(&mut self.expanded_items, idx);
        if self.is_item_expanded(idx) {
            self.unpin_auto_scroll();
        }
        cx.notify();
    }

    pub(super) fn toggle_live_entry_expanded(&mut self, entry_id: usize, cx: &mut Context<Self>) {
        let expanded = self
            .active_stream_mut()
            .is_some_and(|s| toggle_disclosure_key(&mut s.expanded_live_entries, entry_id));
        if expanded {
            self.unpin_auto_scroll();
        }
        cx.notify();
    }

    pub(super) fn toggle_live_work_expanded(&mut self, cx: &mut Context<Self>) {
        let next = if let Some(s) = self.active_stream_mut() {
            s.live_work_expanded = !s.live_work_expanded;
            s.live_work_expanded
        } else {
            !self.appearance.working_expanded()
        };
        self.appearance.set_working_expanded(next);
        if next {
            self.unpin_auto_scroll();
        }
        cx.notify();
    }

    pub(super) fn toggle_live_reasoning_expanded(&mut self, cx: &mut Context<Self>) {
        let expanded = self.active_stream_mut().is_some_and(|s| {
            s.reasoning_expanded = !s.reasoning_expanded;
            s.reasoning_expanded
        });
        if expanded {
            self.unpin_auto_scroll();
        }
        cx.notify();
    }

    pub(super) fn open_thread_menu(
        &mut self,
        thread_id: ThreadId,
        x_px: f32,
        y_px: f32,
        cx: &mut Context<Self>,
    ) {
        self.composer_popover = None;
        self.snooze_menu = None;
        self.snooze_menu_opened_at = None;
        self.thread_menu = Some((thread_id, x_px, y_px));
        self.menu_opened_at = Some(Instant::now());
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn open_snooze_menu(
        &mut self,
        thread_id: ThreadId,
        x_px: f32,
        y_px: f32,
        cx: &mut Context<Self>,
    ) {
        self.composer_popover = None;
        self.thread_menu = None;
        self.menu_opened_at = None;
        if self.snooze_menu.is_some_and(|(id, _, _)| id == thread_id) {
            self.snooze_menu = None;
            self.snooze_menu_opened_at = None;
            cx.notify();
            return;
        }
        self.snooze_menu = Some((thread_id, x_px, y_px));
        self.snooze_menu_opened_at = Some(Instant::now());
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn snooze_thread(
        &mut self,
        thread_id: ThreadId,
        snoozed_until: Option<chrono::DateTime<Utc>>,
        cx: &mut Context<Self>,
    ) {
        self.snooze_menu = None;
        self.snooze_menu_opened_at = None;
        self.thread_menu = None;
        let now_utc = Utc::now();
        let is_snoozing = snoozed_until.is_some_and(|u| u > now_utc);

        let next_active = if is_snoozing && self.active_thread == Some(thread_id) {
            let mut open: Vec<&ThreadSummary> = self
                .threads
                .iter()
                .filter(|t| !t.archived && !t.is_snoozed(now_utc))
                .collect();
            open.sort_by(|a, b| {
                b.pinned
                    .cmp(&a.pinned)
                    .then_with(|| b.updated_at.cmp(&a.updated_at))
            });
            let ids: Vec<ThreadId> = open.into_iter().map(|t| t.id).collect();
            ids.iter().position(|id| *id == thread_id).and_then(|pos| {
                ids.get(pos + 1)
                    .copied()
                    .or_else(|| pos.checked_sub(1).and_then(|p| ids.get(p).copied()))
            })
        } else {
            None
        };

        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            t.snoozed_until = snoozed_until;
            if is_snoozing {
                t.archived = false;
                t.pinned = false;
                self.unread_threads.remove(&thread_id);
            }
            t.updated_at = now_utc;
        }

        if is_snoozing && self.active_thread == Some(thread_id) {
            match next_active {
                Some(next_id) => self.select_thread(next_id, cx),
                None => self.create_new_thread(cx),
            }
        } else {
            cx.notify();
        }

        let toast_msg = match snoozed_until {
            Some(until) => {
                let now_local = chrono::Local::now();
                let until_local = until.with_timezone(&chrono::Local);
                format!(
                    "Snoozed until {}.",
                    format_snooze_until_short(until_local, now_local)
                )
            }
            None => "Unsnoozed session.".into(),
        };
        self.show_toast(toast_msg, false, cx);

        let owner_env = self.thread_env_id(thread_id);
        let owner_env_cb = owner_env.clone();
        self.spawn_env_ipc(
            owner_env,
            LocalIpcRequest::SetThreadSnoozed {
                thread_id,
                snoozed_until,
            },
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::ThreadUpdated(u)) => {
                    app.replace_thread_summary(u);
                    app.sync_environment(owner_env_cb, cx);
                }
                Ok(LocalIpcResponse::Error(e)) => {
                    app.show_toast(e.message, true, cx);
                    app.sync_environment(owner_env_cb, cx);
                }
                Err(e) => {
                    app.show_toast(e, true, cx);
                    app.sync_environment(owner_env_cb, cx);
                }
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn toggle_unread_thread(
        &mut self,
        thread_id: ThreadId,
        unread: bool,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu = None;
        if unread {
            self.unread_threads.insert(thread_id);
        } else {
            self.unread_threads.remove(&thread_id);
        }
        cx.notify();
    }

    pub(super) fn begin_rename(
        &mut self,
        thread_id: ThreadId,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = self
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.title.clone())
            .unwrap_or_default();
        self.thread_menu = None;
        self.active_thread = Some(thread_id);
        self.renaming_thread = Some(thread_id);
        self.rename_input
            .update(cx, |i, cx| i.set_text(title, w, cx));
        w.focus(&self.rename_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn commit_rename(&mut self, title: String, w: &mut Window, cx: &mut Context<Self>) {
        let Some(tid) = self.renaming_thread.take() else {
            return;
        };
        self.focus_prompt(w, cx);
        let cleaned = title.trim().to_string();
        if cleaned.is_empty() {
            cx.notify();
            return;
        }
        let owner_env = self.thread_env_id(tid);
        self.spawn_env_ipc(
            owner_env,
            LocalIpcRequest::RenameThread {
                thread_id: tid,
                title: cleaned,
            },
            |app, res, cx| match res {
                Ok(LocalIpcResponse::ThreadUpdated(u)) => {
                    app.replace_thread_summary_animated(u, cx);
                    cx.notify();
                }
                Ok(LocalIpcResponse::Error(e)) => app.show_toast(e.message, true, cx),
                Err(e) => app.show_toast(e, true, cx),
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn generate_thread_title(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.generating_titles.insert(thread_id);
        self.ensure_anim_loop(cx);
        cx.notify();
        let owner_env = self.thread_env_id(thread_id);
        self.spawn_env_ipc(
            owner_env,
            LocalIpcRequest::GenerateThreadTitle { thread_id },
            move |app, res, cx| {
                app.generating_titles.remove(&thread_id);
                match res {
                    Ok(LocalIpcResponse::ThreadUpdated(u)) => {
                        app.replace_thread_summary_animated(u, cx)
                    }
                    Ok(LocalIpcResponse::Error(e)) => app.show_toast(e.message, true, cx),
                    Err(e) => app.show_toast(e, true, cx),
                    _ => {}
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn toggle_pin_thread(
        &mut self,
        thread_id: ThreadId,
        pinned: bool,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu = None;
        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            t.pinned = pinned;
            if pinned {
                t.archived = false;
            }
            cx.notify();
        }
        let owner_env = self.thread_env_id(thread_id);
        let owner_env_cb = owner_env.clone();
        self.spawn_env_ipc(
            owner_env,
            LocalIpcRequest::SetThreadPinned { thread_id, pinned },
            move |app, res, cx| {
                if matches!(res, Ok(LocalIpcResponse::ThreadUpdated(_))) {
                    app.sync_environment(owner_env_cb, cx);
                }
            },
            cx,
        );
    }

    pub(super) fn toggle_archive_thread(
        &mut self,
        thread_id: ThreadId,
        archived: bool,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu = None;
        self.snooze_menu = None;
        self.snooze_menu_opened_at = None;
        let now_utc = Utc::now();
        // Plan forward navigation in visual order before mutating, matching T3 Code's settle-and-advance.
        let next_active = if archived && self.active_thread == Some(thread_id) {
            let mut open: Vec<&ThreadSummary> = self
                .threads
                .iter()
                .filter(|t| !t.archived && !t.is_snoozed(now_utc))
                .collect();
            open.sort_by(|a, b| {
                b.pinned
                    .cmp(&a.pinned)
                    .then_with(|| b.updated_at.cmp(&a.updated_at))
            });
            let ids: Vec<ThreadId> = open.into_iter().map(|t| t.id).collect();
            ids.iter().position(|id| *id == thread_id).and_then(|pos| {
                ids.get(pos + 1)
                    .copied()
                    .or_else(|| pos.checked_sub(1).and_then(|p| ids.get(p).copied()))
            })
        } else {
            None
        };

        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            t.archived = archived;
            if archived {
                t.pinned = false;
                t.snoozed_until = None;
                self.unread_threads.remove(&thread_id);
            }
            t.updated_at = now_utc;
        }
        if archived && self.active_thread == Some(thread_id) {
            match next_active {
                Some(next_id) => self.select_thread(next_id, cx),
                None => self.create_new_thread(cx),
            }
        } else {
            cx.notify();
        }

        let owner_env = self.thread_env_id(thread_id);
        let owner_env_cb = owner_env.clone();
        self.spawn_env_ipc(
            owner_env,
            LocalIpcRequest::SetThreadArchived {
                thread_id,
                archived,
            },
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::ThreadUpdated(u)) => {
                    app.replace_thread_summary(u);
                    app.sync_environment(owner_env_cb, cx);
                }
                Ok(LocalIpcResponse::Error(e)) => {
                    app.show_toast(e.message, true, cx);
                    app.sync_environment(owner_env_cb, cx);
                }
                Err(e) => {
                    app.show_toast(e, true, cx);
                    app.sync_environment(owner_env_cb, cx);
                }
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn toggle_share_thread(
        &mut self,
        thread_id: ThreadId,
        shared: bool,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu = None;
        let owner_env = self.thread_env_id(thread_id);
        self.spawn_env_ipc(
            owner_env,
            LocalIpcRequest::SetThreadShared {
                thread_id,
                shared_in_ocean: shared,
            },
            move |app, res, cx| {
                if let Ok(LocalIpcResponse::ThreadUpdated(u)) = res {
                    app.replace_thread_summary(u);
                    cx.notify();
                }
            },
            cx,
        );
    }

    pub(super) fn duplicate_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.spawn_ipc(
            LocalIpcRequest::DuplicateThread { thread_id },
            |app, res, cx| {
                if let Ok(LocalIpcResponse::ThreadCreated(dup)) = res {
                    app.active_thread = Some(dup.id);
                    app.threads.insert(0, dup);
                    app.refresh_from_daemon(cx);
                }
            },
            cx,
        );
    }

    pub(super) fn refresh_worktrees(&mut self, cx: &mut Context<Self>) {
        let Some(repo_path) = self.active_repo_root_for_worktrees() else {
            self.worktrees_snapshot = None;
            self.worktrees_snapshot_root = None;
            self.loading_worktrees = false;
            cx.notify();
            return;
        };
        self.loading_worktrees = true;
        self.worktrees_snapshot_root = Some(repo_path.clone());
        self.ensure_anim_loop(cx);
        cx.notify();
        let expected_root = repo_path.clone();
        self.spawn_ipc(
            LocalIpcRequest::ListWorktrees {
                project_path: repo_path,
            },
            move |app, res, cx| {
                if app.worktrees_snapshot_root.as_deref() != Some(expected_root.as_str()) {
                    return;
                }
                app.loading_worktrees = false;
                match res {
                    Ok(LocalIpcResponse::Worktrees(snap)) => {
                        app.worktrees_snapshot = Some(snap);
                    }
                    _ => {
                        app.worktrees_snapshot = None;
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn set_draft_worktree_target(
        &mut self,
        target: DraftWorktreeTarget,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        self.draft_worktree_target = target;
        if close_popover {
            self.composer_popover = None;
            self.popover_opened_at = None;
        }
        self.refresh_workspace_info(cx);
        cx.notify();
    }

    pub(super) fn start_new_worktree_session(
        &mut self,
        target: DraftWorktreeTarget,
        cx: &mut Context<Self>,
    ) {
        self.workspace_card_popover_open = false;
        self.create_new_thread(cx);
        self.draft_worktree_target = target;
        self.refresh_workspace_info(cx);
        self.refresh_worktrees(cx);
        cx.notify();
    }

    pub(super) fn remove_worktree_action(
        &mut self,
        project_path: String,
        worktree_path: String,
        force: bool,
        delete_branch: bool,
        cx: &mut Context<Self>,
    ) {
        let removed_path = worktree_path.clone();
        self.spawn_ipc(
            LocalIpcRequest::RemoveWorktree {
                project_path,
                worktree_path,
                force,
                delete_branch,
            },
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::Ok) => {
                    if let DraftWorktreeTarget::ExistingWorktree { ref path, .. } =
                        app.draft_worktree_target
                        && path == &removed_path
                    {
                        app.draft_worktree_target = DraftWorktreeTarget::Local;
                    }
                    app.show_toast("Removed Git worktree.", false, cx);
                    app.refresh_worktrees(cx);
                    app.refresh_workspace_info(cx);
                }
                Ok(LocalIpcResponse::Error(err)) => {
                    app.show_toast(err.message, true, cx);
                }
                Err(err) => app.show_toast(err, true, cx),
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn delete_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.delete_thread_with_worktree(thread_id, false, cx);
    }

    pub(super) fn delete_thread_with_worktree(
        &mut self,
        thread_id: ThreadId,
        remove_worktree: bool,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu = None;
        let owner_env = self.thread_env_id(thread_id);
        let owner_env_cb = owner_env.clone();
        self.spawn_env_ipc(
            owner_env,
            LocalIpcRequest::DeleteThread {
                thread_id,
                remove_worktree,
            },
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::Ok) => {
                    if let Some(flag) = app.stream_cancels.remove(&thread_id) {
                        flag.store(true, Ordering::Relaxed);
                    }
                    app.active_streams.remove(&thread_id);
                    app.generating_titles.remove(&thread_id);
                    app.unread_threads.remove(&thread_id);
                    if let Some(st) = app.env_states.get_mut(&owner_env_cb) {
                        st.threads.retain(|t| t.id != thread_id);
                    }
                    app.rebuild_unified_threads();
                    if app.active_thread == Some(thread_id) {
                        app.active_thread = app.threads.iter().find(|t| !t.archived).map(|t| t.id);
                        app.events.clear();
                        app.reset_execution_dock();
                    }
                    if remove_worktree {
                        app.show_toast("Deleted session and removed its Git worktree.", false, cx);
                        app.refresh_worktrees(cx);
                    }
                    app.sync_environment(owner_env_cb, cx);
                }
                Ok(LocalIpcResponse::Error(err)) => {
                    app.show_toast(err.message, true, cx);
                }
                Err(err) => app.show_toast(err, true, cx),
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn replace_thread_summary(&mut self, updated: ThreadSummary) {
        let owner_env = self.thread_env_id(updated.id);
        if let Some(st) = self.env_states.get_mut(&owner_env) {
            if let Some(existing) = st.threads.iter_mut().find(|t| t.id == updated.id) {
                *existing = updated.clone();
            } else {
                st.threads.insert(0, updated.clone());
            }
        }
        if let Some(existing) = self.threads.iter_mut().find(|t| t.id == updated.id) {
            *existing = updated;
        } else {
            self.threads.insert(0, updated);
        }
    }

    pub(super) fn active_session_tasks(&self) -> Vec<SessionTaskItem> {
        let live_tools = self.active_stream().map(|s| s.live_tools.as_slice());
        extract_session_tasks(&self.events, live_tools)
    }

    pub(super) fn active_session_subagents(&self) -> Vec<SubagentActivity> {
        let live_subs = self.active_stream().map(|s| s.live_subagents.as_slice());
        extract_session_subagents(&self.events, live_subs)
    }

    pub(super) fn reset_execution_dock(&mut self) {
        self.execution_dock_tab = None;
        self.execution_dock_plan_all_completed = false;
        self.subagent_events_thread = None;
        self.subagent_last_status = None;
        self.subagent_events.clear();
        self.loading_subagent_events = false;
        self.last_subagent_poll_at = None;
    }

    /// Auto-collapse the expanded Tasks/Plan drawer when all checklist items transition
    /// to `completed` or when the active turn finishes/cancels.
    pub(super) fn sync_execution_dock_plan_completion(&mut self) -> bool {
        let tasks = self.active_session_tasks();
        let now_all_completed = !tasks.is_empty() && tasks.iter().all(|t| t.status == "completed");
        let thread_running = self.is_active_thread_running();
        let collapse = should_auto_collapse_plan_tab(
            self.execution_dock_tab,
            self.execution_dock_plan_all_completed,
            now_all_completed,
            thread_running,
        );
        self.execution_dock_plan_all_completed = now_all_completed;
        if collapse {
            self.execution_dock_tab = None;
            return true;
        }
        false
    }

    pub(super) fn toggle_execution_dock_plan(&mut self, cx: &mut Context<Self>) {
        if self.execution_dock_tab == Some(ExecutionDockTab::Plan) {
            self.execution_dock_tab = None;
        } else {
            self.execution_dock_tab = Some(ExecutionDockTab::Plan);
        }
        cx.notify();
    }

    pub(super) fn toggle_execution_dock_subagent(
        &mut self,
        sub: SubagentActivity,
        cx: &mut Context<Self>,
    ) {
        let cid = sub.child_thread_id;
        if self.execution_dock_tab == Some(ExecutionDockTab::Subagent(cid)) {
            self.execution_dock_tab = None;
            cx.notify();
            return;
        }
        let same_cached = self.subagent_events_thread == Some(cid);
        self.execution_dock_tab = Some(ExecutionDockTab::Subagent(cid));
        self.subagent_last_status = Some(sub.status);
        if !same_cached {
            self.subagent_events_thread = Some(cid);
            self.subagent_events.clear();
        }
        self.refresh_subagent_events(cx);
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn close_execution_dock(&mut self, cx: &mut Context<Self>) {
        if self.execution_dock_tab.is_none() {
            return;
        }
        self.execution_dock_tab = None;
        cx.notify();
    }

    pub(super) fn refresh_subagent_events(&mut self, cx: &mut Context<Self>) {
        let Some(ExecutionDockTab::Subagent(cid)) = self.execution_dock_tab else {
            return;
        };
        self.loading_subagent_events = self.subagent_events.is_empty();
        self.last_subagent_poll_at = Some(Instant::now());
        self.spawn_ipc(
            LocalIpcRequest::GetThreadEvents { thread_id: cid },
            move |app, res, cx| {
                if app.execution_dock_tab == Some(ExecutionDockTab::Subagent(cid)) {
                    app.loading_subagent_events = false;
                    if let Ok(LocalIpcResponse::ThreadEvents(events)) = res {
                        let grew = events.len() > app.subagent_events.len();
                        app.subagent_events_thread = Some(cid);
                        app.subagent_events = events;
                        if grew {
                            app.execution_dock_scroll.scroll_to_bottom();
                        }
                    }
                    cx.notify();
                }
            },
            cx,
        );
    }

    pub(super) fn cancel_subagent(&mut self, subagent_id: String, cx: &mut Context<Self>) {
        let Some(tid) = self.active_thread else {
            return;
        };
        let label = subagent_id.clone();
        self.spawn_ipc(
            LocalIpcRequest::CancelSubagent {
                thread_id: tid,
                subagent_id,
            },
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::SubagentCancelled {
                    cancelled: true, ..
                }) => {
                    app.show_toast(format!("Stopping subagent {label}…"), false, cx);
                }
                Ok(LocalIpcResponse::SubagentCancelled {
                    cancelled: false, ..
                }) => {
                    app.show_toast(format!("Subagent {label} already finished."), false, cx);
                }
                Ok(LocalIpcResponse::Error(e)) => app.show_toast(e.message, true, cx),
                Err(e) => app.show_toast(e, true, cx),
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn replace_thread_summary_animated(
        &mut self,
        updated: ThreadSummary,
        cx: &mut Context<Self>,
    ) {
        let prev = self
            .threads
            .iter()
            .find(|t| t.id == updated.id)
            .map(|t| t.title.clone());
        let (tid, next) = (updated.id, updated.title.clone());
        self.replace_thread_summary(updated);
        if let Some(old) = prev {
            self.start_title_animation(tid, &old, &next, cx);
        }
    }
}

pub(super) fn should_auto_collapse_plan_tab(
    current_tab: Option<ExecutionDockTab>,
    prev_all_completed: bool,
    now_all_completed: bool,
    thread_running: bool,
) -> bool {
    current_tab == Some(ExecutionDockTab::Plan)
        && (!thread_running || (!prev_all_completed && now_all_completed))
}

pub(super) fn toggle_disclosure_key<K: Eq + std::hash::Hash>(
    set: &mut std::collections::HashSet<K>,
    key: K,
) -> bool {
    if set.remove(&key) {
        false
    } else {
        set.insert(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_tab_auto_collapses_when_tasks_complete_or_turn_ends() {
        // Mid-turn transition from incomplete -> all completed collapses Plan.
        assert!(should_auto_collapse_plan_tab(
            Some(ExecutionDockTab::Plan),
            false,
            true,
            true,
        ));
        // If already all completed and user manually re-opened while subagents still run, stay open.
        assert!(!should_auto_collapse_plan_tab(
            Some(ExecutionDockTab::Plan),
            true,
            true,
            true,
        ));
        // While running with incomplete tasks, keep user-expanded Plan open.
        assert!(!should_auto_collapse_plan_tab(
            Some(ExecutionDockTab::Plan),
            false,
            false,
            true,
        ));
        // Once the turn finishes or cancels, always collapse Plan even if tasks weren't all checked off.
        assert!(should_auto_collapse_plan_tab(
            Some(ExecutionDockTab::Plan),
            false,
            false,
            false,
        ));
        // Never disturb an open subagent transcript tab.
        assert!(!should_auto_collapse_plan_tab(
            Some(ExecutionDockTab::Subagent(ThreadId::new())),
            false,
            true,
            false,
        ));
    }
}

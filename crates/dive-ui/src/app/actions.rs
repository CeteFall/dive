use super::helpers::*;
use super::*;
use crate::composer_triggers::{
    SlashCommand, TriggerKind, apply_completion, build_candidates, collect_project_files,
    discover_skills, expand_skills_in_prompt, parse_active_trigger,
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
    ClipboardItem, Context, Focusable, Image, KeyDownEvent, PathPromptOptions, SharedString,
    Window,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

impl DiveApp {
    /// Spawn a background IPC request and deliver the response to `on_done` on the UI thread.
    pub(super) fn spawn_ipc<F>(&self, req: LocalIpcRequest, on_done: F, cx: &mut Context<Self>)
    where
        F: FnOnce(&mut Self, Result<LocalIpcResponse, String>, &mut Context<Self>) + 'static,
    {
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call(&req) })
                .await;
            let _ = this.update(cx, |app, cx| on_done(app, res, cx));
        })
        .detach();
    }

    /// Spawn a runtime-settings IPC mutation and apply the returned `RuntimeSettings` snapshot.
    pub(super) fn spawn_runtime_ipc(
        &self,
        req: LocalIpcRequest,
        toast_msg: Option<String>,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        self.spawn_ipc(
            req,
            move |app, res, cx| app.apply_runtime_ipc_result(res, toast_msg, close_popover, cx),
            cx,
        );
    }

    pub fn focus_prompt(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.prompt_input.focus_handle(cx), cx);
    }

    pub(super) fn on_new_thread(&mut self, _: &NewThread, w: &mut Window, cx: &mut Context<Self>) {
        self.create_new_thread(cx);
        self.focus_prompt(w, cx);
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

    pub(super) fn rendered_title(&self, thread_id: ThreadId, fallback: &str) -> (String, bool, bool) {
        self.title_anims
            .get(&thread_id)
            .map_or_else(|| (fallback.to_string(), false, false), TitleRewriteAnim::sample)
    }

    pub(super) fn has_active_animations(&self) -> bool {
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
        let recent = |t: Option<Instant>, ms: u64| t.is_some_and(|x| x.elapsed() < Duration::from_millis(ms));
        recent(self.modal_opened_at, 200)
            || recent(self.popover_opened_at, 160)
            || recent(self.project_menu_opened_at, 160)
            || recent(self.menu_opened_at, 160)
            || matches!((&self.toast, self.toast_shown_at), (Some((_, is_err)), Some(t)) if !is_err || t.elapsed() < Duration::from_millis(180))
    }

    pub(super) fn ensure_anim_loop(&mut self, cx: &mut Context<Self>) {
        if self.anim_loop_active {
            return;
        }
        self.anim_loop_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(16)).await;
                let keep = this.update(cx, |app, cx| {
                    app.tick_animations(cx);
                    let active = app.has_active_animations();
                    if !active {
                        app.anim_loop_active = false;
                    }
                    cx.notify();
                    active
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn tick_animations(&mut self, cx: &mut Context<Self>) {
        let (mut title_upd, mut title_gen, mut advanced) = (None, None, false);
        if let Some(stream) = &mut self.streaming {
            let (chg, upd, generating) = stream.drain_and_advance();
            advanced = chg;
            title_upd = upd;
            if generating {
                title_gen = Some(stream.thread_id);
            }
        }
        if let Some(tid) = title_gen {
            self.generating_title = Some(tid);
        }
        if let Some(updated) = title_upd {
            self.generating_title = None;
            self.replace_thread_summary_animated(updated, cx);
        }
        if advanced {
            self.scroll_handle.scroll_to_bottom();
        }

        self.title_anims.retain(|_, a| !a.is_done());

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

        self.drain_terminal_events(cx);
    }

    pub(super) fn effective_project_dir(&self) -> Option<PathBuf> {
        if let Some(tid) = self.active_thread {
            if let Some(p) = self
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
        }
        self.active_project()
            .map(|p| PathBuf::from(&p.path))
            .filter(|p| p.is_dir())
    }

    pub(super) fn copy_message_content(&mut self, idx: usize, content: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(content));
        self.copied_message = Some((idx, Instant::now()));
        self.ensure_anim_loop(cx);
        cx.notify();
    }

    pub(super) fn jump_to_event_index(&mut self, event_idx: usize, turn_idx: usize, cx: &mut Context<Self>) {
        self.last_jumped_turn = Some(turn_idx);
        self.scroll_handle.scroll_to_top_of_item(event_idx);
        cx.notify();
    }

    pub(super) fn handle_key_down(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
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
        self.show_toast(format!("Reset \"{}\" to default.", action.label()), false, cx);
    }

    pub(super) fn reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        self.keybindings.reset_all();
        self.recording_keybinding = None;
        self.apply_keybindings_live(cx);
        self.show_toast("All shortcuts reset to defaults.", false, cx);
    }

    pub(super) fn on_toggle_settings(&mut self, _: &ToggleSettings, _: &mut Window, cx: &mut Context<Self>) {
        let next = self.settings_open.is_none().then_some(SettingsTab::General);
        self.set_settings_open(next, cx);
    }

    pub(super) fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.set_sidebar_open(!self.sidebar_open, cx);
    }

    pub(super) fn on_focus_composer(&mut self, _: &FocusComposer, w: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = None;
        self.focus_prompt(w, cx);
        cx.notify();
    }

    pub(super) fn on_toggle_message_style(&mut self, _: &ToggleMessageStyle, _: &mut Window, cx: &mut Context<Self>) {
        self.message_style = match self.message_style {
            MessageStyle::Standard => MessageStyle::Subtle,
            MessageStyle::Subtle => MessageStyle::Standard,
        };
        cx.notify();
    }

    pub(super) fn on_escape(&mut self, _: &EscapeAction, w: &mut Window, cx: &mut Context<Self>) {
        if self.composer_trigger.is_some() {
            self.composer_trigger = None;
            self.composer_candidates.clear();
            self.composer_selected_idx = 0;
        } else if self.recording_keybinding.take().is_some()
            || self.lightbox_image.take().is_some()
            || self.composer_popover.take().is_some()
            || self.thread_menu.take().is_some()
            || self.toast.take().is_some()
        {
        } else if self.project_menu_open {
            self.project_menu_open = false;
            self.project_menu_opened_at = None;
        } else if self.workspace_card_popover_open {
            self.workspace_card_popover_open = false;
        } else if self.renaming_thread.take().is_some() || self.settings_open.take().is_some() {
            self.focus_prompt(w, cx);
        } else if !self.sidebar_search_query.is_empty()
            || self.sidebar_search_input.focus_handle(cx).is_focused(w)
        {
            self.clear_sidebar_search(w, cx);
            self.focus_prompt(w, cx);
            return;
        } else {
            return;
        }
        cx.notify();
    }

    fn cycle_thread(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible: Vec<ThreadId> = self.threads.iter().filter(|t| !t.archived).map(|t| t.id).collect();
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

    pub(super) fn on_prev_thread(&mut self, _: &PrevThread, _: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread(-1, cx);
    }

    pub(super) fn on_next_thread(&mut self, _: &NextThread, _: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread(1, cx);
    }

    fn select_slot(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.settings_open.is_some() {
            let tabs = [
                SettingsTab::General,
                SettingsTab::Keybindings,
                SettingsTab::Models,
                SettingsTab::Ocean,
            ];
            self.settings_open = Some(tabs[idx.min(3)]);
            cx.notify();
        } else if let Some(tid) = self
            .threads
            .iter()
            .filter(|t| !t.archived)
            .nth(idx)
            .map(|t| t.id)
        {
            self.select_thread(tid, cx);
        }
    }

    pub(super) fn on_select_slot_1(&mut self, _: &SelectSlot1, _: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(0, cx);
    }
    pub(super) fn on_select_slot_2(&mut self, _: &SelectSlot2, _: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(1, cx);
    }
    pub(super) fn on_select_slot_3(&mut self, _: &SelectSlot3, _: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(2, cx);
    }
    pub(super) fn on_select_slot_4(&mut self, _: &SelectSlot4, _: &mut Window, cx: &mut Context<Self>) {
        self.select_slot(3, cx);
    }

    pub(super) fn on_refresh_daemon(&mut self, _: &RefreshDaemon, _: &mut Window, cx: &mut Context<Self>) {
        self.refresh_from_daemon(cx);
        self.show_toast("Synced with local Whale daemon.", false, cx);
    }

    pub(super) fn on_close_window(&mut self, _: &CloseWindow, w: &mut Window, _: &mut Context<Self>) {
        w.remove_window();
    }

    pub(super) fn start_sync_loop(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(2500)).await;
                let ok = this.update(cx, |app, cx| {
                    if !app.sending_prompt {
                        app.refresh_from_daemon(cx);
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
        let ipc = self.ipc.clone();
        let active_tid = self.active_thread;

        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    let status = ipc.call(&LocalIpcRequest::Status)?;
                    let threads = ipc.call(&LocalIpcRequest::ListThreads).ok();
                    let presence = ipc.call(&LocalIpcRequest::ListPresence).ok();
                    let peers = ipc.call(&LocalIpcRequest::ListPeers).ok();
                    let approvals = ipc.call(&LocalIpcRequest::ListApprovals).ok();
                    let runtime_cfg = ipc.call(&LocalIpcRequest::GetRuntimeSettings).ok();
                    let events = active_tid.and_then(|thread_id| {
                        ipc.call(&LocalIpcRequest::GetThreadEvents { thread_id }).ok()
                    });
                    Ok::<_, String>((status, threads, presence, peers, approvals, runtime_cfg, events))
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                match snap {
                    Ok((status, threads, presence, peers, approvals, runtime_cfg, events)) => {
                        app.daemon_online = true;
                        if let Some(LocalIpcResponse::RuntimeSettings(rt)) = runtime_cfg {
                            let seed = !app.llm_synced_once;
                            app.runtime_settings = rt;
                            if seed {
                                app.llm_synced_once = true;
                                if let Some(active) = app.active_provider().cloned() {
                                    app.load_provider_into_form_silent(&active, cx);
                                }
                                app.refresh_workspace_info(cx);
                            }
                        }
                        if let LocalIpcResponse::Status { profile, islands, .. } = status {
                            app.profile = Some(profile);
                            app.islands = islands;
                        }
                        if let Some(LocalIpcResponse::Threads(list)) = threads {
                            app.initial_sync_done = true;
                            let old: HashMap<ThreadId, String> =
                                app.threads.iter().map(|t| (t.id, t.title.clone())).collect();
                            for item in &list {
                                if let Some(prev) = old.get(&item.id) {
                                    if prev != &item.title && !app.title_anims.contains_key(&item.id) {
                                        app.start_title_animation(item.id, prev, &item.title, cx);
                                    }
                                }
                            }
                            app.threads = list;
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
                    cx.background_executor().timer(Duration::from_millis(650)).await;
                    let _ = this.update(cx, |app, cx| app.refresh_from_daemon(cx));
                })
                .detach();
            }
            Err(err) => self.show_toast(err, true, cx),
        }
    }

    pub(super) fn create_new_thread(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn select_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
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
        std::path::Path::new(wt)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| Some(wt.to_string()))
    }

    pub(super) fn active_session_project_label(&self) -> Option<String> {
        if let Some(tid) = self.active_thread {
            if let Some(t) = self.threads.iter().find(|t| t.id == tid) {
                return self.project_label_for_worktree(t.worktree.as_deref());
            }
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
                Some(path) => t.worktree.as_deref() == Some(path),
                None => t.worktree.as_deref().map(str::trim).unwrap_or("").is_empty(),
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
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        self.active_thread = None;
        self.loading_thread = None;
        self.events.clear();
        self.expanded_items.clear();
        self.spawn_runtime_ipc(LocalIpcRequest::SelectProject { project_id }, None, false, cx);
    }

    pub(super) fn open_add_project_picker(&mut self, cx: &mut Context<Self>) {
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        cx.notify();

        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select Project Folder".into()),
        });
        let ipc = self.ipc.clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(chosen) = paths.into_iter().next() else { return };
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
                app.apply_runtime_ipc_result(res, Some("Added project.".into()), false, cx);
            });
        })
        .detach();
    }

    pub(super) fn remove_project(&mut self, id: String, cx: &mut Context<Self>) {
        self.spawn_runtime_ipc(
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
                    if !self.image_preview_cache.contains_key(&key) {
                        if let Some(decoded) = decode_attachment_preview(att) {
                            self.image_preview_cache.insert(key, decoded);
                        }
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
            if self.pending_images.len() >= MAX_PENDING_IMAGES {
                last_err = Some(format!("Maximum {MAX_PENDING_IMAGES} images per message."));
                break;
            }
            let id = self.alloc_image_id();
            match load_image_from_path(&path, id) {
                Ok(p) => {
                    self.pending_images.push(p);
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

    pub(super) fn attach_image_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.handle_pasted_images(Vec::new(), paths, cx);
    }

    pub(super) fn open_image_picker(&mut self, cx: &mut Context<Self>) {
        self.composer_popover = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach Images".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let _ = this.update(cx, |app, cx| app.attach_image_paths(paths, cx));
        })
        .detach();
    }

    pub(super) fn remove_pending_image(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending_images.retain(|img| img.id != id);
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

    pub(super) fn update_composer_autocomplete(&mut self, text: &str, cx: &mut Context<Self>) {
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

    pub(super) fn handle_composer_nav(&mut self, key: InputNavKey, w: &mut Window, cx: &mut Context<Self>) {
        if self.composer_trigger.is_none() || self.composer_candidates.is_empty() {
            return;
        }
        let len = self.composer_candidates.len();
        match key {
            InputNavKey::Up => {
                self.composer_selected_idx = (self.composer_selected_idx + len - 1) % len;
                cx.notify();
            }
            InputNavKey::Down => {
                self.composer_selected_idx = (self.composer_selected_idx + 1) % len;
                cx.notify();
            }
            InputNavKey::Tab => self.accept_composer_candidate(self.composer_selected_idx, w, cx),
        }
    }

    pub(super) fn accept_composer_candidate(&mut self, idx: usize, w: &mut Window, cx: &mut Context<Self>) {
        let (Some(trigger), Some(cand)) = (
            self.composer_trigger.take(),
            self.composer_candidates.get(idx).cloned(),
        ) else {
            return;
        };
        self.composer_candidates.clear();
        self.composer_selected_idx = 0;
        if let Some(cmd) = cand.slash_cmd {
            self.prompt_input.update(cx, |i, cx| i.clear(w, cx));
            self.execute_slash_command(cmd, w, cx);
            return;
        }
        let next = apply_completion(&self.prompt_input.read(cx).text(), trigger.token_start, &cand.insert_text);
        self.prompt_input.update(cx, |i, cx| i.set_text(next, w, cx));
        self.focus_prompt(w, cx);
        cx.notify();
    }

    fn execute_slash_command(&mut self, cmd: SlashCommand, w: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            SlashCommand::New | SlashCommand::Clear => {
                self.create_new_thread(cx);
                self.focus_prompt(w, cx);
            }
            SlashCommand::Model => self.toggle_composer_popover(ComposerPopover::ProviderModel, cx),
            SlashCommand::Effort => self.toggle_composer_popover(ComposerPopover::Effort, cx),
            SlashCommand::Sandbox => self.toggle_composer_popover(ComposerPopover::Sandbox, cx),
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
        }
    }

    pub(super) fn handle_prompt_submit(&mut self, text: String, w: &mut Window, cx: &mut Context<Self>) {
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

    fn send_prompt_text(&mut self, prompt: String, w: &mut Window, cx: &mut Context<Self>) {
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
            self.show_toast("Local daemon is still starting. Retry in a moment.", true, cx);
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

        self.sending_prompt = true;
        self.toast = None;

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
            step_briefs: Vec::new(),
            live_tools: Vec::new(),
            tools_expanded: false,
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
            let cancel_bg = cancel_flag.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let (tid, created) = match existing_tid {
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
                        cancel_bg,
                        |frame| {
                            if let LocalIpcResponse::StreamChunk { chunk, .. } = frame {
                                let _ = stream_tx.send(chunk);
                            }
                        },
                    )?;
                    let events = ipc.call(&LocalIpcRequest::GetThreadEvents { thread_id: tid })?;
                    Ok::<_, String>((tid, created, turn, events))
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                let final_title = app
                    .streaming
                    .as_mut()
                    .and_then(|s| s.drain_and_advance().1);
                let cancelled = cancel_flag.load(Ordering::Relaxed);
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
                    Ok((tid, created, turn, events)) => {
                        app.active_thread = Some(tid);
                        if let Some(s) = created {
                            app.replace_thread_summary(s);
                        }
                        if let Some(upd) = final_title {
                            app.replace_thread_summary_animated(upd, cx);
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
                        app.refresh_workspace_info(cx);
                        app.refresh_from_daemon(cx);
                    }
                    Err(err) if !cancelled => app.show_toast(err, true, cx),
                    Err(_) => {}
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

    pub(super) fn load_provider_into_form_silent(&mut self, p: &ProviderProfile, cx: &mut Context<Self>) {
        self.editing_provider_id = Some(p.id.clone());
        self.editing_provider_protocol = p.protocol;
        self.editing_provider_preset_id = p.preset_id.clone();
        self.discovered_models.clear();
        self.provider_name_input.update(cx, |i, cx| i.set_text_silent(p.name.clone(), cx));
        self.base_url_input.update(cx, |i, cx| i.set_text_silent(p.base_url.clone(), cx));
        self.model_input.update(cx, |i, cx| i.set_text_silent(p.models.join(", "), cx));
        let ph = Self::key_placeholder_for(p);
        self.api_key_input.update(cx, |i, cx| {
            i.set_text_silent(String::new(), cx);
            i.set_placeholder(ph, cx);
        });
    }

    pub(super) fn load_provider_into_form(&mut self, p: &ProviderProfile, w: &mut Window, cx: &mut Context<Self>) {
        self.editing_provider_id = Some(p.id.clone());
        self.editing_provider_protocol = p.protocol;
        self.editing_provider_preset_id = p.preset_id.clone();
        self.discovered_models.clear();
        self.provider_name_input.update(cx, |i, cx| i.set_text(p.name.clone(), w, cx));
        self.base_url_input.update(cx, |i, cx| i.set_text(p.base_url.clone(), w, cx));
        self.model_input.update(cx, |i, cx| i.set_text(p.models.join(", "), w, cx));
        let ph = Self::key_placeholder_for(p);
        self.api_key_input.update(cx, |i, cx| {
            i.clear(w, cx);
            i.set_placeholder(ph, cx);
        });
        cx.notify();
    }

    pub(super) fn select_provider_preset(&mut self, preset: &ProviderPreset, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(existing) = self
            .runtime_settings
            .providers
            .iter()
            .find(|p| p.preset_id.as_deref() == Some(preset.id.as_str()) || p.id == preset.id)
            .cloned()
        {
            self.load_provider_into_form(&existing, w, cx);
            w.focus(&self.api_key_input.focus_handle(cx), cx);
            return;
        }
        self.editing_provider_id = None;
        self.editing_provider_protocol = preset.protocol;
        self.editing_provider_preset_id = Some(preset.id.clone());
        self.discovered_models.clear();
        self.provider_name_input.update(cx, |i, cx| i.set_text(preset.name.clone(), w, cx));
        self.base_url_input.update(cx, |i, cx| i.set_text(preset.base_url.clone(), w, cx));
        self.model_input.update(cx, |i, cx| i.set_text(preset.default_models.join(", "), w, cx));
        self.api_key_input.update(cx, |i, cx| {
            i.clear(w, cx);
            i.set_placeholder(preset.api_key_placeholder.clone(), cx);
        });
        if preset.requires_api_key {
            w.focus(&self.api_key_input.focus_handle(cx), cx);
        } else {
            w.focus(&self.base_url_input.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub(super) fn start_custom_provider_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.editing_provider_id = None;
        self.editing_provider_protocol = ProviderProtocol::OpenAiCompatible;
        self.editing_provider_preset_id = None;
        self.discovered_models.clear();
        for (input, ph) in [
            (&self.provider_name_input, "e.g. Company Gateway, Local SGLang, My Proxy"),
            (&self.base_url_input, "https://api.example.com/v1"),
            (&self.model_input, "model-1, model-2 (or click Fetch Models)"),
            (&self.api_key_input, "sk-... (optional for local endpoints)"),
        ] {
            input.update(cx, |i, cx| {
                i.clear(w, cx);
                i.set_placeholder(ph, cx);
            });
        }
        w.focus(&self.provider_name_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn set_editing_provider_protocol(&mut self, protocol: ProviderProtocol, cx: &mut Context<Self>) {
        self.editing_provider_protocol = protocol;
        let ph = match protocol {
            ProviderProtocol::OpenAiCompatible => "https://api.example.com/v1",
            ProviderProtocol::Anthropic => "https://api.anthropic.com/v1",
        };
        self.base_url_input.update(cx, |i, cx| i.set_placeholder(ph, cx));
        cx.notify();
    }

    pub(super) fn fetch_provider_models_for_form(&mut self, cx: &mut Context<Self>) {
        if self.fetching_provider_models {
            return;
        }
        let base_url = self.base_url_input.read(cx).text().trim().to_string();
        if base_url.is_empty() {
            self.show_toast("Enter a Base URL before fetching models.", true, cx);
            return;
        }
        let api_key = Some(self.api_key_input.read(cx).text().trim().to_string())
            .filter(|s| !s.is_empty());
        let req = LocalIpcRequest::FetchProviderModels {
            provider_id: self.editing_provider_id.clone(),
            protocol: self.editing_provider_protocol,
            base_url,
            api_key,
        };
        self.fetching_provider_models = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        self.spawn_ipc(
            req,
            |app, res, cx| {
                app.fetching_provider_models = false;
                match res {
                    Ok(LocalIpcResponse::ProviderModels(models)) if models.is_empty() => {
                        app.show_toast("Connected, but endpoint returned no models.", false, cx);
                    }
                    Ok(LocalIpcResponse::ProviderModels(models)) => {
                        let count = models.len();
                        let existing = app.model_input.read(cx).text().trim().to_string();
                        if existing.is_empty() || existing == "local-model" {
                            let initial: Vec<String> = models.iter().take(6).cloned().collect();
                            app.model_input
                                .update(cx, |i, cx| i.set_text_silent(initial.join(", "), cx));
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
                    Ok(LocalIpcResponse::Error(e)) => {
                        app.show_toast(format!("Model discovery failed: {}", e.message), true, cx);
                    }
                    Err(e) => app.show_toast(format!("Model discovery failed: {e}"), true, cx),
                    _ => cx.notify(),
                }
            },
            cx,
        );
    }

    pub(super) fn toggle_discovered_model_in_form(&mut self, model: String, w: &mut Window, cx: &mut Context<Self>) {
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
        self.model_input.update(cx, |i, cx| i.set_text(current.join(", "), w, cx));
        cx.notify();
    }

    pub(super) fn toggle_composer_popover(&mut self, target: ComposerPopover, cx: &mut Context<Self>) {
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

    pub(super) fn apply_runtime_ipc_result(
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
                let prev_proj = self.runtime_settings.active_project_id.clone();
                self.runtime_settings = snap;
                if self.runtime_settings.active_project_id != prev_proj {
                    self.refresh_workspace_info(cx);
                }
                if let Some(msg) = toast_msg {
                    self.show_toast(msg, false, cx);
                } else {
                    cx.notify();
                }
            }
            Ok(LocalIpcResponse::Error(e)) => self.show_toast(e.message, true, cx),
            Err(e) => self.show_toast(e, true, cx),
            _ => {}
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

    pub(super) fn select_model(&mut self, model: String, close_popover: bool, cx: &mut Context<Self>) {
        self.spawn_runtime_ipc(LocalIpcRequest::SelectModel { model }, None, close_popover, cx);
    }

    pub(super) fn set_reasoning_effort(&mut self, effort: ReasoningEffort, close_popover: bool, cx: &mut Context<Self>) {
        self.spawn_runtime_ipc(LocalIpcRequest::SetReasoningEffort { effort }, None, close_popover, cx);
    }

    pub(super) fn set_sandbox_mode(&mut self, mode: SandboxMode, close_popover: bool, cx: &mut Context<Self>) {
        let notice = (mode == SandboxMode::FullAccess)
            .then(|| "Sandbox set to Full Access — unrestricted host files & commands enabled.".into());
        self.spawn_runtime_ipc(LocalIpcRequest::SetSandboxMode { mode }, notice, close_popover, cx);
    }

    pub(super) fn save_provider_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let name = self.provider_name_input.read(cx).text().trim().to_string();
        let base_url = self.base_url_input.read(cx).text().trim().to_string();
        let api_key = Some(self.api_key_input.read(cx).text().trim().to_string())
            .filter(|s| !s.is_empty());
        let models: Vec<String> = self
            .model_input
            .read(cx)
            .text()
            .split([',', '\n'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if name.is_empty() || base_url.is_empty() || models.is_empty() {
            self.show_toast("Provider name, Base URL, and at least one model are required.", true, cx);
            return;
        }
        self.api_key_input.update(cx, |i, cx| i.clear(w, cx));
        let toast_name = name.clone();
        let req = LocalIpcRequest::UpsertProvider {
            id: self.editing_provider_id.clone().unwrap_or_default(),
            name,
            protocol: self.editing_provider_protocol,
            base_url,
            api_key,
            models,
            preset_id: self.editing_provider_preset_id.clone(),
            make_active: true,
        };
        self.spawn_ipc(
            req,
            move |app, res, cx| {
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
            },
            cx,
        );
    }

    pub(super) fn delete_provider(&mut self, id: String, cx: &mut Context<Self>) {
        let deleted = id.clone();
        self.spawn_ipc(
            LocalIpcRequest::DeleteProvider { id },
            move |app, res, cx| {
                app.apply_runtime_ipc_result(res, Some("Removed provider.".into()), false, cx);
                if app.editing_provider_id.as_deref() == Some(deleted.as_str()) {
                    if let Some(active) = app.active_provider().cloned() {
                        app.load_provider_into_form_silent(&active, cx);
                    }
                }
            },
            cx,
        );
    }

    pub(super) fn grant_peer_role(&mut self, role: RolePreset, w: &mut Window, cx: &mut Context<Self>) {
        let peer_hex = self.peer_input.read(cx).text().trim().to_string();
        if peer_hex.is_empty() {
            self.show_toast("Paste a peer WhaleId first.", true, cx);
            return;
        }
        self.peer_input.update(cx, |i, cx| i.clear(w, cx));
        self.spawn_ipc(
            LocalIpcRequest::GrantPeer {
                peer: WhaleId(peer_hex),
                role,
                allowed_repos: vec![],
                require_host_approval: true,
            },
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::Ok) => {
                    app.show_toast(format!("Granted {role:?} access."), false, cx);
                    app.refresh_from_daemon(cx);
                }
                Ok(LocalIpcResponse::Error(e)) => app.show_toast(e.message, true, cx),
                Err(e) => app.show_toast(e, true, cx),
                _ => {}
            },
            cx,
        );
    }

    pub(super) fn revoke_peer(&mut self, peer: WhaleId, cx: &mut Context<Self>) {
        self.spawn_ipc(
            LocalIpcRequest::RevokePeer { peer },
            |app, _, cx| {
                app.show_toast("Revoked peer capability grant.", false, cx);
                app.refresh_from_daemon(cx);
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
        self.spawn_ipc(
            LocalIpcRequest::DecideApproval { approval_id, decision },
            |app, _, cx| app.refresh_from_daemon(cx),
            cx,
        );
    }

    pub(super) fn is_item_expanded(&self, idx: usize) -> bool {
        if self.expand_reasoning_by_default {
            !self.expanded_items.contains(&idx)
        } else {
            self.expanded_items.contains(&idx)
        }
    }

    pub(super) fn toggle_item_expanded(&mut self, idx: usize, cx: &mut Context<Self>) {
        if !self.expanded_items.remove(&idx) {
            self.expanded_items.insert(idx);
        }
        cx.notify();
    }

    pub(super) fn open_thread_menu(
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

    pub(super) fn begin_rename(&mut self, thread_id: ThreadId, w: &mut Window, cx: &mut Context<Self>) {
        let title = self
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.title.clone())
            .unwrap_or_default();
        self.thread_menu = None;
        self.active_thread = Some(thread_id);
        self.renaming_thread = Some(thread_id);
        self.rename_input.update(cx, |i, cx| i.set_text(title, w, cx));
        w.focus(&self.rename_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn commit_rename(&mut self, title: String, w: &mut Window, cx: &mut Context<Self>) {
        let Some(tid) = self.renaming_thread.take() else { return };
        self.focus_prompt(w, cx);
        let cleaned = title.trim().to_string();
        if cleaned.is_empty() {
            cx.notify();
            return;
        }
        self.spawn_ipc(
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
        self.generating_title = Some(thread_id);
        self.ensure_anim_loop(cx);
        cx.notify();
        self.spawn_ipc(
            LocalIpcRequest::GenerateThreadTitle { thread_id },
            |app, res, cx| {
                app.generating_title = None;
                match res {
                    Ok(LocalIpcResponse::ThreadUpdated(u)) => app.replace_thread_summary_animated(u, cx),
                    Ok(LocalIpcResponse::Error(e)) => app.show_toast(e.message, true, cx),
                    Err(e) => app.show_toast(e, true, cx),
                    _ => {}
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn toggle_pin_thread(&mut self, thread_id: ThreadId, pinned: bool, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.spawn_ipc(
            LocalIpcRequest::SetThreadPinned { thread_id, pinned },
            |app, res, cx| {
                if matches!(res, Ok(LocalIpcResponse::ThreadUpdated(_))) {
                    app.refresh_from_daemon(cx);
                }
            },
            cx,
        );
    }

    pub(super) fn toggle_archive_thread(&mut self, thread_id: ThreadId, archived: bool, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.spawn_ipc(
            LocalIpcRequest::SetThreadArchived { thread_id, archived },
            move |app, res, cx| {
                if matches!(res, Ok(LocalIpcResponse::ThreadUpdated(_))) {
                    if archived && app.active_thread == Some(thread_id) {
                        app.active_thread = app
                            .threads
                            .iter()
                            .find(|t| t.id != thread_id && !t.archived)
                            .map(|t| t.id);
                        app.events.clear();
                    }
                    app.show_toast(
                        if archived { "Session settled." } else { "Session reopened." },
                        false,
                        cx,
                    );
                    app.refresh_from_daemon(cx);
                }
            },
            cx,
        );
    }

    pub(super) fn toggle_share_thread(&mut self, thread_id: ThreadId, shared: bool, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.spawn_ipc(
            LocalIpcRequest::SetThreadShared {
                thread_id,
                shared_in_ocean: shared,
            },
            move |app, res, cx| {
                if let Ok(LocalIpcResponse::ThreadUpdated(u)) = res {
                    app.replace_thread_summary(u);
                    app.show_toast(
                        if shared { "Thread shared in Ocean." } else { "Thread set to local only." },
                        false,
                        cx,
                    );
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
                    app.show_toast("Duplicated thread.", false, cx);
                    app.refresh_from_daemon(cx);
                }
            },
            cx,
        );
    }

    pub(super) fn delete_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_menu = None;
        self.spawn_ipc(
            LocalIpcRequest::DeleteThread { thread_id },
            move |app, res, cx| {
                if matches!(res, Ok(LocalIpcResponse::Ok)) {
                    app.threads.retain(|t| t.id != thread_id);
                    if app.active_thread == Some(thread_id) {
                        app.active_thread = app.threads.iter().find(|t| !t.archived).map(|t| t.id);
                        app.events.clear();
                    }
                    app.show_toast("Deleted thread.", false, cx);
                    app.refresh_from_daemon(cx);
                }
            },
            cx,
        );
    }

    pub(super) fn replace_thread_summary(&mut self, updated: ThreadSummary) {
        if let Some(existing) = self.threads.iter_mut().find(|t| t.id == updated.id) {
            *existing = updated;
        } else {
            self.threads.insert(0, updated);
        }
    }

    pub(super) fn replace_thread_summary_animated(&mut self, updated: ThreadSummary, cx: &mut Context<Self>) {
        let prev = self.threads.iter().find(|t| t.id == updated.id).map(|t| t.title.clone());
        let (tid, next) = (updated.id, updated.title.clone());
        self.replace_thread_summary(updated);
        if let Some(old) = prev {
            self.start_title_animation(tid, &old, &next, cx);
        }
    }
}

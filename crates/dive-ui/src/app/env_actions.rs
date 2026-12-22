use super::helpers::*;
use super::*;
use crate::ssh_setup::{SshSetupOptions, SshSetupProgress, run_ssh_auto_setup};
use dive_proto::{
    DEFAULT_REMOTE_PORT, EnvironmentPairingBundle, IslandEndpoint, LocalIpcRequest,
    LocalIpcResponse, ProviderProfile, WhaleId, normalize_tcp_address,
};
use gpui::{ClipboardItem, Context, Focusable, Window};
use std::sync::mpsc;
use std::time::{Duration, Instant};

impl DiveApp {
    pub(super) fn is_remote_active(&self) -> bool {
        self.active_env_id != LOCAL_ENVIRONMENT_ID
    }

    pub(super) fn active_env(&self) -> &EnvironmentConfig {
        self.env_store
            .get(&self.active_env_id)
            .unwrap_or_else(|| self.env_store.active())
    }

    pub(super) fn env_live_state(&self, env_id: &str) -> Option<&EnvironmentLiveState> {
        self.env_states.get(env_id)
    }

    pub(super) fn settings_target_runtime(&self) -> RuntimeSettingsSnapshot {
        if self.settings_target_env_id == self.active_env_id {
            return self.runtime_settings.clone();
        }
        self.env_states
            .get(&self.settings_target_env_id)
            .and_then(|s| s.runtime_settings.clone())
            .unwrap_or_else(default_runtime_settings)
    }

    pub(super) fn settings_target_active_provider(&self) -> Option<ProviderProfile> {
        let rt = self.settings_target_runtime();
        rt.providers
            .iter()
            .find(|p| p.id == rt.active_provider_id)
            .or_else(|| rt.providers.first())
            .cloned()
    }

    pub(super) fn active_route_summary(&self, env_id: &str) -> Option<(String, Option<u64>)> {
        let env = self.env_store.get(env_id)?;
        let st = self.env_states.get(env_id)?;
        let rid = st.active_route_id.as_deref()?;
        let route = env.routes.iter().find(|r| r.id == rid)?;
        let rtt = match st.route_health.get(rid) {
            Some(RouteHealth::Reachable { latency_ms }) => Some(*latency_ms),
            _ => st.active_route_rtt_ms,
        };
        Some((route.label.clone(), rtt))
    }

    pub(super) fn connected_env_ids(&self) -> Vec<String> {
        self.env_store
            .environments
            .iter()
            .filter(|e| {
                self.env_states
                    .get(&e.id)
                    .is_some_and(|st| st.status.is_connected())
                    || (e.id == self.active_env_id && self.daemon_online)
            })
            .map(|e| e.id.clone())
            .collect()
    }

    pub(super) fn env_display_name(&self, env_id: &str) -> String {
        self.env_store
            .get(env_id)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| env_id.to_string())
    }

    /// Spawn a background IPC call against any configured environment (`env_id`) with
    /// automatic multi-route failover, updating that environment's active route & RTT health.
    pub(super) fn spawn_env_ipc<F>(
        &self,
        env_id: String,
        req: LocalIpcRequest,
        on_done: F,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(&mut Self, Result<LocalIpcResponse, String>, &mut Context<Self>) + 'static,
    {
        let Some(env_cfg) = self.env_store.get(&env_id).cloned() else {
            return;
        };
        let hint = self
            .env_states
            .get(&env_id)
            .and_then(|s| s.active_route_id.clone());
        let ipc = self.ipc.clone();
        let tunnels = self.ssh_tunnels.clone();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { ipc.call_env(&env_cfg, hint.as_deref(), &req, &tunnels) })
                .await;
            let _ = this.update(cx, |app, cx| match res {
                Ok((route_id, rtt_ms, resp)) => {
                    let st = app.env_states.entry(env_id.clone()).or_default();
                    st.status = EnvConnectionStatus::Connected;
                    st.active_route_id = Some(route_id.clone());
                    st.active_route_rtt_ms = Some(rtt_ms);
                    st.route_health
                        .insert(route_id, RouteHealth::Reachable { latency_ms: rtt_ms });
                    on_done(app, Ok(resp), cx);
                }
                Err(err) => {
                    on_done(app, Err(err), cx);
                }
            });
        })
        .detach();
    }

    /// Spawn a runtime-settings mutation against a specific environment (`env_id`) and apply
    /// the returned `RuntimeSettingsSnapshot` to both `env_states[env_id]` and (if active) workspace.
    pub(super) fn spawn_env_runtime_ipc(
        &self,
        env_id: String,
        req: LocalIpcRequest,
        toast_msg: Option<String>,
        close_popover: bool,
        cx: &mut Context<Self>,
    ) {
        let target_id = env_id.clone();
        self.spawn_env_ipc(
            env_id,
            req,
            move |app, res, cx| {
                app.apply_env_runtime_ipc_result(&target_id, res, toast_msg, close_popover, cx)
            },
            cx,
        );
    }

    pub(super) fn apply_env_runtime_ipc_result(
        &mut self,
        env_id: &str,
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
                let st = self.env_states.entry(env_id.to_string()).or_default();
                st.runtime_settings = Some(snap.clone());
                if self.active_env_id == env_id {
                    let prev_proj = self.runtime_settings.active_project_id.clone();
                    self.runtime_settings = snap;
                    if self.runtime_settings.active_project_id != prev_proj {
                        self.refresh_workspace_info(cx);
                    }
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

    pub(super) fn thread_env_id(&self, tid: ThreadId) -> String {
        self.thread_envs
            .get(&tid)
            .cloned()
            .unwrap_or_else(|| self.active_env_id.clone())
    }

    /// Merge thread lists from ALL enabled/connected environments into the unified sidebar list.
    pub(super) fn rebuild_unified_threads(&mut self) {
        let mut merged: Vec<ThreadSummary> = Vec::new();
        let mut owner_map: HashMap<ThreadId, String> = HashMap::new();
        for env in &self.env_store.environments {
            let enabled = env.is_local || env.auto_connect;
            if !enabled {
                continue;
            }
            let Some(st) = self.env_states.get(&env.id) else {
                continue;
            };
            for t in &st.threads {
                if owner_map.insert(t.id, env.id.clone()).is_none() {
                    merged.push(t.clone());
                }
            }
        }
        merged.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        self.thread_envs = owner_map;
        self.threads = merged;
    }

    /// Transparently focus the workspace execution context (composer, runtime settings, worktrees)
    /// onto `env_id` without clearing the unified multi-environment sidebar thread list.
    pub(super) fn switch_workspace_env_context(&mut self, env_id: String, cx: &mut Context<Self>) {
        if self.active_env_id == env_id {
            return;
        }
        if !self.env_store.set_active(&env_id) {
            return;
        }
        self.active_env_id = env_id.clone();
        self.settings_target_env_id = env_id.clone();
        self.selected_env_in_settings = env_id.clone();
        self.draft_worktree_target = DraftWorktreeTarget::Local;
        self.worktrees_snapshot = None;
        self.worktrees_snapshot_root = None;
        self.project_files_cache.clear();
        self.project_files_root = None;
        self.git_branch = None;
        self.git_changes.clear();
        self.selected_diff_file = None;
        self.selected_diff_text.clear();
        self.llm_synced_once = false;

        if let Some(st) = self.env_states.get(&env_id).cloned() {
            self.daemon_online = st.status.is_connected();
            self.profile = st.profile;
            self.islands = st.islands;
            self.presence = st.presence;
            self.peers = st.peers;
            self.approvals = st.approvals;
            self.runtime_settings = st
                .runtime_settings
                .unwrap_or_else(default_runtime_settings);
        } else {
            self.daemon_online = false;
            self.profile = None;
            self.islands.clear();
            self.presence.clear();
            self.peers.clear();
            self.approvals.clear();
            self.runtime_settings = default_runtime_settings();
        }
        if let Some(active) = self.active_provider().cloned() {
            self.load_provider_into_form_silent(&active, cx);
        }
    }

    /// Explicitly switch the active workspace environment from the topbar / empty-state /
    /// project switcher menu. Starts a clean draft session if the currently viewed thread
    /// belongs to another machine, and refreshes runtime settings + workspace info.
    pub(super) fn select_workspace_environment(&mut self, env_id: String, cx: &mut Context<Self>) {
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        if let Some(env) = self.env_store.get(&env_id).cloned()
            && !env.is_local
            && !env.auto_connect
        {
            self.connect_environment(env_id.clone(), cx);
        }
        if self.active_env_id == env_id {
            cx.notify();
            return;
        }
        if self
            .active_thread
            .is_some_and(|tid| self.thread_env_id(tid) != env_id)
        {
            self.active_thread = None;
            self.events.clear();
            self.loading_thread = None;
            self.expanded_items.clear();
            self.expanded_full_items.clear();
            self.text_selection.clear();
        }
        self.switch_workspace_env_context(env_id, cx);
        self.refresh_from_daemon(cx);
        self.refresh_workspace_info(cx);
        cx.notify();
    }

    pub(super) fn select_settings_target_env(&mut self, env_id: String, cx: &mut Context<Self>) {
        if self.env_store.get(&env_id).is_none() {
            return;
        }
        self.collapse_provider_editors(cx);
        self.settings_target_env_id = env_id.clone();
        self.selected_env_in_settings = env_id.clone();
        if let Some(active) = self.settings_target_active_provider() {
            self.load_provider_into_form_silent(&active, cx);
        } else {
            self.editing_provider_id = None;
            self.editing_provider_preset_id = None;
        }
        self.sync_environment(env_id, cx);
        cx.notify();
    }

    /// Fetch live Status, RuntimeSettings, Peers, Approvals, Presence, and Thread count
    /// for any environment (Local or Remote) without disturbing the active workspace unless matching.
    pub(super) fn sync_environment(&mut self, env_id: String, cx: &mut Context<Self>) {
        if env_id == self.active_env_id {
            self.refresh_from_daemon(cx);
            return;
        }
        let Some(env_cfg) = self.env_store.get(&env_id).cloned() else {
            return;
        };
        if !self.syncing_envs.insert(env_id.clone()) {
            return;
        }
        let hint = {
            let st = self.env_states.entry(env_id.clone()).or_default();
            if !st.status.is_connected() {
                st.status = EnvConnectionStatus::Connecting;
            }
            st.active_route_id.clone()
        };
        let ipc = self.ipc.clone();
        let tunnels = self.ssh_tunnels.clone();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let reqs = [
                        LocalIpcRequest::Status,
                        LocalIpcRequest::ListThreads,
                        LocalIpcRequest::ListPresence,
                        LocalIpcRequest::ListPeers,
                        LocalIpcRequest::ListApprovals,
                        LocalIpcRequest::GetRuntimeSettings,
                    ];
                    ipc.call_env_batch(&env_cfg, hint.as_deref(), &reqs, &tunnels)
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                app.syncing_envs.remove(&env_id);
                match res {
                    Ok((route_id, rtt_ms, resps)) => {
                        let mut it = resps.into_iter();
                        let status_r = it.next();
                        let threads_r = it.next();
                        let presence_r = it.next();
                        let peers_r = it.next();
                        let approvals_r = it.next();
                        let runtime_r = it.next();

                        let had_runtime = app
                            .env_states
                            .get(&env_id)
                            .and_then(|s| s.runtime_settings.as_ref())
                            .is_some();

                        let st = app.env_states.entry(env_id.clone()).or_default();
                        st.status = EnvConnectionStatus::Connected;
                        st.active_route_id = Some(route_id.clone());
                        st.active_route_rtt_ms = Some(rtt_ms);
                        st.route_health
                            .insert(route_id, RouteHealth::Reachable { latency_ms: rtt_ms });
                        st.last_synced_at = Some(Instant::now());

                        if let Some(LocalIpcResponse::Status {
                            profile,
                            islands,
                            direct_addrs,
                            remote_listen_addr,
                        }) = status_r
                        {
                            if let Some(cfg) = app.env_store.get_mut(&env_id)
                                && cfg.whale_id.is_none()
                            {
                                cfg.whale_id = Some(profile.whale_id.clone());
                            }
                            st.profile = Some(profile);
                            st.islands = islands;
                            st.direct_addrs = direct_addrs;
                            st.remote_listen_addr = remote_listen_addr;
                        }
                        let mut threads_updated = false;
                        if let Some(LocalIpcResponse::Threads(list)) = threads_r {
                            st.threads = list;
                            threads_updated = true;
                        }
                        if let Some(LocalIpcResponse::Presence(p)) = presence_r {
                            st.presence = p;
                        }
                        if let Some(LocalIpcResponse::Peers(p)) = peers_r {
                            st.peers = p;
                        }
                        if let Some(LocalIpcResponse::Approvals(a)) = approvals_r {
                            st.approvals = a;
                        }
                        if let Some(LocalIpcResponse::RuntimeSettings(rt)) = runtime_r {
                            st.runtime_settings = Some(rt);
                            if !had_runtime
                                && app.settings_target_env_id == env_id
                                && let Some(active) = app.settings_target_active_provider()
                            {
                                app.load_provider_into_form_silent(&active, cx);
                            }
                        }
                        if threads_updated {
                            app.initial_sync_done = true;
                            app.rebuild_unified_threads();
                        }
                    }
                    Err(err) => {
                        if env_id == LOCAL_ENVIRONMENT_ID && !app.auto_start_attempted {
                            app.auto_start_attempted = true;
                            app.start_local_daemon(cx);
                        } else {
                            let st = app.env_states.entry(env_id.clone()).or_default();
                            st.status = EnvConnectionStatus::Error(err);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn sync_all_other_environments(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .env_store
            .environments
            .iter()
            .filter(|e| e.id != self.active_env_id && (e.is_local || e.auto_connect))
            .map(|e| e.id.clone())
            .collect();
        for id in ids {
            self.sync_environment(id, cx);
        }
    }

    pub(super) fn connect_environment(&mut self, env_id: String, cx: &mut Context<Self>) {
        if env_id == LOCAL_ENVIRONMENT_ID {
            self.auto_start_attempted = false;
            self.start_local_daemon(cx);
            return;
        }
        if let Some(env) = self.env_store.get_mut(&env_id) {
            env.auto_connect = true;
            self.env_store.save();
        }
        self.sync_environment(env_id.clone(), cx);
        self.probe_env_routes(env_id, cx);
    }

    pub(super) fn disconnect_environment(&mut self, env_id: String, cx: &mut Context<Self>) {
        if env_id == LOCAL_ENVIRONMENT_ID {
            return;
        }
        if let Some(env) = self.env_store.get_mut(&env_id) {
            env.auto_connect = false;
            self.env_store.save();
        }
        self.ssh_tunnels.close_prefix(&format!("{env_id}::"));
        if let Some(st) = self.env_states.get_mut(&env_id) {
            st.status = EnvConnectionStatus::Disconnected;
            st.active_route_id = None;
            st.active_route_rtt_ms = None;
            st.threads.clear();
        }
        self.rebuild_unified_threads();
        if self.active_env_id == env_id {
            self.active_thread = None;
            self.events.clear();
            self.switch_workspace_env_context(LOCAL_ENVIRONMENT_ID.to_string(), cx);
            self.refresh_from_daemon(cx);
            self.refresh_workspace_info(cx);
        } else {
            cx.notify();
        }
    }

    /// Concurrently probe all enabled routes of `env_id`, record RTT latency or error per route,
    /// and automatically promote the highest-priority reachable route when in Auto mode.
    pub(super) fn probe_env_routes(&mut self, env_id: String, cx: &mut Context<Self>) {
        if env_id == LOCAL_ENVIRONMENT_ID && !self.ipc.is_socket_ready() {
            self.auto_start_attempted = true;
            self.start_local_daemon(cx);
            return;
        }
        let Some(env_cfg) = self.env_store.get(&env_id).cloned() else {
            return;
        };
        if env_cfg.routes.is_empty() {
            self.show_toast("No routes configured for this environment.", true, cx);
            return;
        }
        self.probing_env_routes.insert(env_id.clone());
        {
            let st = self.env_states.entry(env_id.clone()).or_default();
            for r in &env_cfg.routes {
                if r.enabled {
                    st.route_health.insert(r.id.clone(), RouteHealth::Probing);
                }
            }
        }
        self.ensure_anim_loop(cx);
        cx.notify();

        let ipc = self.ipc.clone();
        let tunnels = self.ssh_tunnels.clone();
        let env_id_bg = env_id.clone();

        cx.spawn(async move |this, cx| {
            let results: Vec<(String, RouteHealth)> = cx
                .background_executor()
                .spawn(async move {
                    let enabled_routes: Vec<EnvironmentRoute> = env_cfg
                        .routes
                        .iter()
                        .filter(|r| r.enabled)
                        .cloned()
                        .collect();
                    let auth = env_cfg.auth_token.clone();
                    std::thread::scope(|s| {
                        let handles: Vec<_> = enabled_routes
                            .into_iter()
                            .map(|route| {
                                let ipc_r = ipc.clone();
                                let tunnels_r = tunnels.clone();
                                let auth_r = auth.clone();
                                let eid = env_id_bg.clone();
                                s.spawn(move || {
                                    let res = ipc_r.probe_route(
                                        &eid,
                                        &route,
                                        auth_r.as_deref(),
                                        &tunnels_r,
                                    );
                                    (route.id, RouteHealth::from(res))
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .filter_map(|h| h.join().ok())
                            .collect()
                    })
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                app.probing_env_routes.remove(&env_id);
                let mut reachable_count = 0usize;
                let mut best_auto: Option<(u32, u64, String)> = None;
                let env_ref = app.env_store.get(&env_id).cloned();

                {
                    let st = app.env_states.entry(env_id.clone()).or_default();
                    for (rid, health) in results {
                        if let RouteHealth::Reachable { latency_ms } = &health {
                            reachable_count += 1;
                            if let Some(ref cfg) = env_ref
                                && let Some(r) = cfg.routes.iter().find(|r| r.id == rid)
                            {
                                let cand = (r.priority, *latency_ms, rid.clone());
                                if best_auto.as_ref().is_none_or(|cur| cand < *cur) {
                                    best_auto = Some(cand);
                                }
                            }
                        }
                        st.route_health.insert(rid, health);
                    }
                    if let Some((_, rtt, best_rid)) = best_auto {
                        let pinned = env_ref
                            .as_ref()
                            .and_then(|c| c.preferred_route_id.as_deref());
                        let use_rid = match pinned {
                            Some(p)
                                if matches!(
                                    st.route_health.get(p),
                                    Some(RouteHealth::Reachable { .. })
                                ) =>
                            {
                                p.to_string()
                            }
                            _ => best_rid,
                        };
                        st.active_route_id = Some(use_rid);
                        st.active_route_rtt_ms = Some(rtt);
                        st.status = EnvConnectionStatus::Connected;
                    }
                }

                if reachable_count > 0 {
                    app.sync_environment(env_id.clone(), cx);
                    app.show_toast(
                        format!(
                            "Probed routes: {reachable_count} reachable route{}.",
                            if reachable_count == 1 { "" } else { "s" }
                        ),
                        false,
                        cx,
                    );
                } else {
                    app.show_toast("No enabled routes are currently reachable.", true, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn set_connect_server_mode(
        &mut self,
        mode: ConnectServerMode,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect_server_mode = mode;
        self.ssh_setup_error = None;
        match mode {
            ConnectServerMode::SshAutoSetup => {
                w.focus(&self.ssh_target_input.focus_handle(cx), cx);
            }
            ConnectServerMode::RemoteLink => {
                w.focus(&self.env_pair_uri_input.focus_handle(cx), cx);
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_env_routes_expanded(&mut self, env_id: String, cx: &mut Context<Self>) {
        if !self.expanded_env_routes.remove(&env_id) {
            self.expanded_env_routes.insert(env_id);
        }
        cx.notify();
    }

    pub(super) fn open_add_route_dialog(
        &mut self,
        env_id: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.env_row_menu = None;
        self.env_dialog_open = true;
        self.adding_route_for_env_id = Some(env_id.clone());
        self.editing_remote_env_id = None;
        self.selected_env_in_settings = env_id;
        self.adding_route_kind = RouteKindChoice::Tcp;
        self.env_route_label_input.update(cx, |i, cx| i.clear(w, cx));
        self.env_route_addr_input.update(cx, |i, cx| {
            i.clear(w, cx);
            i.set_placeholder(RouteKindChoice::Tcp.address_placeholder(), cx);
        });
        self.env_route_extra_input.update(cx, |i, cx| {
            i.clear(w, cx);
            i.set_placeholder(RouteKindChoice::Tcp.extra_placeholder(), cx);
        });
        w.focus(&self.env_route_addr_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn close_env_dialog(&mut self, cx: &mut Context<Self>) {
        self.env_dialog_open = false;
        self.adding_route_for_env_id = None;
        self.editing_remote_env_id = None;
        self.ssh_setup_error = None;
        cx.notify();
    }

    pub(super) fn start_ssh_auto_setup_from_form(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ssh_setup_running {
            return;
        }
        let target = self.ssh_target_input.read(cx).text().trim().to_string();
        if target.is_empty() {
            self.show_toast(
                "Enter an SSH target (e.g. ubuntu@10.0.0.5 or an ~/.ssh/config alias).",
                true,
                cx,
            );
            return;
        }
        let port_raw = self.ssh_port_input.read(cx).text().trim().to_string();
        let remote_port = if port_raw.is_empty() {
            DEFAULT_REMOTE_PORT
        } else {
            let Ok(p) = port_raw.parse::<u16>() else {
                self.show_toast(format!("Invalid remote port `{port_raw}`."), true, cx);
                return;
            };
            if p == 0 {
                self.show_toast("Remote port must be between 1 and 65535.", true, cx);
                return;
            }
            p
        };
        let server_name = Some(self.env_name_input.read(cx).text().trim().to_string())
            .filter(|s| !s.is_empty());
        let identity_file = Some(self.ssh_key_input.read(cx).text().trim().to_string())
            .filter(|s| !s.is_empty());
        let force_reinstall = self.ssh_setup_force_reinstall;

        self.env_name_input.update(cx, |i, cx| i.clear(w, cx));
        self.launch_ssh_auto_setup(
            SshSetupOptions {
                target,
                server_name,
                remote_port,
                identity_file,
                force_reinstall,
            },
            cx,
        );
    }

    pub(super) fn rerun_ssh_setup_for_env(
        &mut self,
        env_id: String,
        force_reinstall: bool,
        cx: &mut Context<Self>,
    ) {
        if self.ssh_setup_running {
            return;
        }
        let Some(env) = self.env_store.get(&env_id).cloned() else {
            return;
        };
        let Some((target, remote_port, identity_file)) = env.routes.iter().find_map(|r| match &r.kind {
            RouteKind::SshTunnel {
                target,
                remote_port,
                identity_file,
            } => Some((target.clone(), *remote_port, identity_file.clone())),
            _ => None,
        }) else {
            self.show_toast("This environment has no SSH route configured.", true, cx);
            return;
        };
        self.env_row_menu = None;
        self.env_dialog_open = true;
        self.adding_route_for_env_id = None;
        self.editing_remote_env_id = None;
        self.connect_server_mode = ConnectServerMode::SshAutoSetup;
        self.launch_ssh_auto_setup(
            SshSetupOptions {
                target,
                server_name: Some(env.name),
                remote_port,
                identity_file,
                force_reinstall,
            },
            cx,
        );
    }

    fn launch_ssh_auto_setup(&mut self, opts: SshSetupOptions, cx: &mut Context<Self>) {
        self.ssh_setup_running = true;
        self.ssh_setup_error = None;
        self.ssh_setup_progress = Some(SshSetupProgress {
            step: 1,
            total_steps: 4,
            message: format!("Connecting to {} via SSH…", opts.target),
            detail: None,
        });
        self.ensure_anim_loop(cx);
        cx.notify();

        let (prog_tx, prog_rx) = mpsc::channel::<SshSetupProgress>();
        let (done_tx, done_rx) = mpsc::channel();

        cx.background_executor()
            .spawn(async move {
                let res = run_ssh_auto_setup(&opts, |p| {
                    let _ = prog_tx.send(p);
                });
                let _ = done_tx.send(res);
            })
            .detach();

        cx.spawn(async move |this, cx| {
            loop {
                let mut latest_progress = None;
                while let Ok(p) = prog_rx.try_recv() {
                    latest_progress = Some(p);
                }
                if let Some(p) = latest_progress {
                    let _ = this.update(cx, |app, cx| {
                        app.ssh_setup_progress = Some(p);
                        cx.notify();
                    });
                }

                match done_rx.try_recv() {
                    Ok(Ok(res)) => {
                        let _ = this.update(cx, |app, cx| {
                            app.ssh_setup_running = false;
                            app.ssh_setup_progress = None;
                            app.ssh_setup_error = None;
                            let name = res.bundle.name.clone();
                            let os_arch = format!("{}/{}", res.remote_os, res.remote_arch);
                            let action = res.binary_action.clone();
                            let id = app.env_store.import_ssh_setup(res.bundle, res.ssh_route);
                            app.env_states.entry(id.clone()).or_default();
                            app.selected_env_in_settings = id.clone();
                            app.settings_target_env_id = id.clone();
                            app.env_dialog_open = false;
                            app.adding_route_for_env_id = None;
                            app.editing_remote_env_id = None;
                            app.ssh_target_input
                                .update(cx, |i, cx| i.set_text_silent(String::new(), cx));
                            app.show_toast(
                                format!("Connected {name} via SSH ({os_arch} · {action})."),
                                false,
                                cx,
                            );
                            app.probe_env_routes(id, cx);
                        });
                        break;
                    }
                    Ok(Err(err)) => {
                        let _ = this.update(cx, |app, cx| {
                            app.ssh_setup_running = false;
                            app.ssh_setup_progress = None;
                            app.ssh_setup_error = Some(err.clone());
                            app.show_toast(err, true, cx);
                        });
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        let _ = this.update(cx, |app, cx| {
                            app.ssh_setup_running = false;
                            app.ssh_setup_progress = None;
                            cx.notify();
                        });
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(80))
                            .await;
                    }
                }
            }
        })
        .detach();
    }

    pub(super) fn import_pairing_uri_from_input(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.env_pair_uri_input.read(cx).text().trim().to_string();
        if raw.is_empty() {
            self.show_toast(
                "Enter a dive-env:// pairing link or direct host:7420 address.",
                true,
                cx,
            );
            return;
        }
        if raw.starts_with("ssh://") {
            self.show_toast(
                "Switch to the SSH option to connect over SSH.",
                true,
                cx,
            );
            return;
        }
        let custom_name = Some(self.env_name_input.read(cx).text().trim().to_string())
            .filter(|s| !s.is_empty());
        let custom_token = Some(self.env_token_input.read(cx).text().trim().to_string())
            .filter(|s| !s.is_empty());

        match EnvironmentPairingBundle::decode_uri(&raw) {
            Ok(mut bundle) => {
                if let Some(name) = custom_name {
                    bundle.name = name;
                }
                if let Some(token) = custom_token {
                    bundle.auth_token = Some(token);
                }
                let name = bundle.name.clone();
                let id = self.env_store.import_pairing_bundle(bundle);
                self.env_states.entry(id.clone()).or_default();
                self.selected_env_in_settings = id.clone();
                self.settings_target_env_id = id.clone();
                self.env_dialog_open = false;
                self.adding_route_for_env_id = None;
                self.editing_remote_env_id = None;
                self.env_pair_uri_input.update(cx, |i, cx| i.clear(w, cx));
                self.env_name_input.update(cx, |i, cx| i.clear(w, cx));
                self.env_token_input.update(cx, |i, cx| i.clear(w, cx));
                self.show_toast(format!("Added \"{name}\". Connecting…"), false, cx);
                self.probe_env_routes(id, cx);
            }
            Err(err) => {
                self.show_toast(format!("Invalid address or pairing link: {err}"), true, cx);
            }
        }
    }

    pub(super) fn start_add_remote_env_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.env_row_menu = None;
        self.env_dialog_open = true;
        self.adding_route_for_env_id = None;
        self.connect_server_mode = ConnectServerMode::SshAutoSetup;
        self.editing_remote_env_id = None;
        self.ssh_setup_error = None;
        self.env_name_input.update(cx, |i, cx| i.clear(w, cx));
        self.env_token_input.update(cx, |i, cx| i.clear(w, cx));
        self.env_pair_uri_input.update(cx, |i, cx| i.clear(w, cx));
        w.focus(&self.ssh_target_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn start_edit_remote_env_form(
        &mut self,
        env_id: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(env) = self.env_store.get(&env_id).cloned() else {
            return;
        };
        if env.is_local {
            return;
        }
        self.env_row_menu = None;
        self.env_dialog_open = true;
        self.adding_route_for_env_id = None;
        self.editing_remote_env_id = Some(env_id);
        self.env_name_input
            .update(cx, |i, cx| i.set_text(env.name, w, cx));
        self.env_token_input.update(cx, |i, cx| i.clear(w, cx));
        w.focus(&self.env_name_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn save_remote_env_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let name = self.env_name_input.read(cx).text().trim().to_string();
        let token = Some(self.env_token_input.read(cx).text().trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(edit_id) = self.editing_remote_env_id.clone() {
            if name.is_empty() {
                self.show_toast("Environment name cannot be empty.", true, cx);
                return;
            }
            let auto_connect = self
                .env_store
                .get(&edit_id)
                .map(|e| e.auto_connect)
                .unwrap_or(true);
            self.env_store
                .update_remote_meta(&edit_id, name.clone(), token, auto_connect);
            self.editing_remote_env_id = None;
            self.env_dialog_open = false;
            self.env_token_input.update(cx, |i, cx| i.clear(w, cx));
            self.show_toast(format!("Updated \"{name}\"."), false, cx);
            self.sync_environment(edit_id, cx);
        }
    }

    pub(super) fn delete_remote_environment(&mut self, env_id: String, cx: &mut Context<Self>) {
        if env_id == LOCAL_ENVIRONMENT_ID {
            return;
        }
        let name = self.env_display_name(&env_id);
        self.ssh_tunnels.close_prefix(&format!("{env_id}::"));
        if self.env_store.remove_remote(&env_id) {
            self.env_states.remove(&env_id);
            if self.selected_env_in_settings == env_id {
                self.selected_env_in_settings = LOCAL_ENVIRONMENT_ID.to_string();
            }
            if self.settings_target_env_id == env_id {
                self.settings_target_env_id = LOCAL_ENVIRONMENT_ID.to_string();
            }
            if self.editing_remote_env_id.as_deref() == Some(env_id.as_str()) {
                self.editing_remote_env_id = None;
            }
            if self.active_env_id == env_id {
                self.active_thread = None;
                self.events.clear();
                self.switch_workspace_env_context(LOCAL_ENVIRONMENT_ID.to_string(), cx);
                self.refresh_from_daemon(cx);
                self.refresh_workspace_info(cx);
            }
            self.rebuild_unified_threads();
            self.show_toast(format!("Removed server \"{name}\"."), false, cx);
        }
    }

    pub(super) fn set_adding_route_kind(&mut self, kind: RouteKindChoice, cx: &mut Context<Self>) {
        self.adding_route_kind = kind;
        self.env_route_addr_input
            .update(cx, |i, cx| i.set_placeholder(kind.address_placeholder(), cx));
        self.env_route_extra_input
            .update(cx, |i, cx| i.set_placeholder(kind.extra_placeholder(), cx));
        cx.notify();
    }

    fn build_route_from_inputs(
        &self,
        priority: u32,
        cx: &Context<Self>,
    ) -> Result<EnvironmentRoute, String> {
        let label_raw = self.env_route_label_input.read(cx).text().trim().to_string();
        let label = if label_raw.is_empty() {
            self.adding_route_kind.default_route_label().to_string()
        } else {
            label_raw
        };
        let addr_raw = self.env_route_addr_input.read(cx).text().trim().to_string();
        let extra_raw = self.env_route_extra_input.read(cx).text().trim().to_string();

        match self.adding_route_kind {
            RouteKindChoice::Tcp => {
                if addr_raw.is_empty() {
                    return Err("Enter a TCP host:port (e.g. 192.168.1.50:7420).".into());
                }
                let normalized = normalize_tcp_address(&addr_raw);
                Ok(EnvironmentRoute::tcp("", label, normalized, priority))
            }
            RouteKindChoice::SshTunnel => {
                let target = addr_raw
                    .strip_prefix("ssh://")
                    .unwrap_or(&addr_raw)
                    .trim()
                    .to_string();
                if target.is_empty() {
                    return Err("Enter an SSH target (e.g. user@host).".into());
                }
                let remote_port = if extra_raw.is_empty() {
                    DEFAULT_REMOTE_PORT
                } else {
                    extra_raw
                        .parse::<u16>()
                        .map_err(|_| format!("Invalid remote port `{extra_raw}`."))?
                };
                Ok(EnvironmentRoute::ssh_tunnel(
                    "",
                    label,
                    target,
                    remote_port,
                    None,
                    priority,
                ))
            }
            RouteKindChoice::OceanP2p => {
                if addr_raw.is_empty() {
                    return Err("Enter the remote server's WhaleId (64-char hex).".into());
                }
                let wid = WhaleId(addr_raw);
                if wid.as_bytes_32().is_err() {
                    return Err("Invalid WhaleId: expected 64-character hex public key.".into());
                }
                let mut islands = Vec::new();
                for (idx, part) in extra_raw
                    .split([',', ' '])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .enumerate()
                {
                    let url = url::Url::parse(part)
                        .map_err(|e| format!("Invalid Island URL `{part}`: {e}"))?;
                    islands.push(IslandEndpoint {
                        name: format!("island-{}", idx + 1),
                        url,
                        region: None,
                    });
                }
                Ok(EnvironmentRoute::ocean_p2p("", label, wid, islands, priority))
            }
        }
    }

    pub(super) fn add_route_to_selected_env(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let env_id = self
            .adding_route_for_env_id
            .clone()
            .unwrap_or_else(|| self.selected_env_in_settings.clone());
        let next_prio = self
            .env_store
            .get(&env_id)
            .map(|e| e.routes.len() as u32)
            .unwrap_or(0);
        let route = match self.build_route_from_inputs(next_prio, cx) {
            Ok(r) => r,
            Err(err) => {
                self.show_toast(err, true, cx);
                return;
            }
        };
        let label = route.label.clone();
        if self.env_store.add_route(&env_id, route).is_some() {
            self.expanded_env_routes.insert(env_id.clone());
            self.env_dialog_open = false;
            self.adding_route_for_env_id = None;
            self.env_route_label_input.update(cx, |i, cx| i.clear(w, cx));
            self.env_route_addr_input.update(cx, |i, cx| i.clear(w, cx));
            self.env_route_extra_input.update(cx, |i, cx| i.clear(w, cx));
            self.show_toast(format!("Added route \"{label}\"."), false, cx);
            self.probe_env_routes(env_id, cx);
        }
    }

    pub(super) fn remove_route_from_env(
        &mut self,
        env_id: String,
        route_id: String,
        cx: &mut Context<Self>,
    ) {
        if self
            .env_store
            .get(&env_id)
            .is_some_and(|e| e.routes.len() <= 1)
        {
            self.show_toast("An environment needs at least one route.", true, cx);
            return;
        }
        self.ssh_tunnels
            .close_prefix(&format!("{env_id}::{route_id}"));
        if self.env_store.remove_route(&env_id, &route_id) {
            if let Some(st) = self.env_states.get_mut(&env_id) {
                st.route_health.remove(&route_id);
                if st.active_route_id.as_deref() == Some(route_id.as_str()) {
                    st.active_route_id = None;
                }
            }
            self.show_toast("Removed route.", false, cx);
        }
    }

    pub(super) fn move_route_priority(
        &mut self,
        env_id: String,
        route_id: String,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        if self.env_store.move_route(&env_id, &route_id, delta) {
            let _ = self.env_store.set_preferred_route(&env_id, None);
            cx.notify();
        }
    }

    pub(super) fn open_remote_project_modal(
        &mut self,
        env_id: String,
        cx: &mut Context<Self>,
    ) {
        self.project_menu_open = false;
        self.project_menu_opened_at = None;
        self.new_session_modal_open = false;
        self.remote_project_target_env_id = Some(env_id);
        self.remote_project_modal_open = true;
        self.pending_focus_remote_project = true;
        self.remote_project_path_input
            .update(cx, |i, cx| i.set_text_silent(String::new(), cx));
        cx.notify();
    }

    pub(super) fn close_remote_project_modal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.remote_project_modal_open {
            return;
        }
        self.remote_project_modal_open = false;
        self.pending_focus_remote_project = false;
        self.remote_project_target_env_id = None;
        self.remote_project_path_input
            .update(cx, |i, cx| i.clear(w, cx));
        if self.settings_open.is_none() {
            self.focus_prompt(w, cx);
        } else {
            w.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    pub(super) fn submit_remote_project_path(
        &mut self,
        raw_path: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = raw_path.trim().to_string();
        if path.is_empty() {
            self.show_toast("Enter a remote directory path (e.g. ~/repo).", true, cx);
            return;
        }
        let target_env_id = self
            .remote_project_target_env_id
            .clone()
            .unwrap_or_else(|| self.active_env_id.clone());
        let is_workspace_env = target_env_id == self.active_env_id;
        self.close_remote_project_modal(w, cx);
        let env_label = self.env_display_name(&target_env_id);
        self.spawn_env_ipc(
            target_env_id.clone(),
            LocalIpcRequest::AddProject {
                path,
                name: None,
                make_active: true,
            },
            move |app, res, cx| {
                if is_workspace_env && matches!(res, Ok(LocalIpcResponse::RuntimeSettings(_))) {
                    app.active_thread = None;
                    app.loading_thread = None;
                    app.events.clear();
                }
                app.apply_env_runtime_ipc_result(
                    &target_env_id,
                    res,
                    Some(format!("Added project on {env_label}.")),
                    false,
                    cx,
                );
            },
            cx,
        );
    }

    pub(super) fn copy_server_pairing_uri(&mut self, env_id: String, cx: &mut Context<Self>) {
        let label = self.env_display_name(&env_id);
        self.spawn_env_ipc(
            env_id.clone(),
            LocalIpcRequest::GetRemotePairingInfo,
            move |app, res, cx| match res {
                Ok(LocalIpcResponse::RemotePairingInfo(bundle)) => match bundle.encode_uri() {
                    Ok(uri) => {
                        if let Some(st) = app.env_states.get_mut(&env_id) {
                            st.pairing_uri = Some(uri.clone());
                        }
                        cx.write_to_clipboard(ClipboardItem::new_string(uri));
                        app.show_toast(
                            format!("Copied pairing URI for {label} to clipboard."),
                            false,
                            cx,
                        );
                    }
                    Err(e) => app.show_toast(format!("Encode failed: {e}"), true, cx),
                },
                Ok(LocalIpcResponse::Error(e)) => app.show_toast(e.message, true, cx),
                Err(e) => app.show_toast(e, true, cx),
                _ => {}
            },
            cx,
        );
    }

    /// Push the currently edited Provider form to ALL connected environments (Local + Remote).
    pub(super) fn push_provider_form_to_all_connected(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((toast_name, req)) = self.build_provider_upsert_request(true, w, cx) else {
            return;
        };
        let connected = self.connected_env_ids();
        if connected.is_empty() {
            self.show_toast("No connected servers available.", true, cx);
            return;
        }
        self.provider_autosave_dirty = false;
        self.provider_autosave_seq = self.provider_autosave_seq.wrapping_add(1);
        self.collapse_provider_editors(cx);
        let total = connected.len();
        for env_id in connected {
            let target_id = env_id.clone();
            let t_name = toast_name.clone();
            self.spawn_env_ipc(
                env_id,
                req.clone(),
                move |app, res, cx| {
                    app.apply_env_runtime_ipc_result(
                        &target_id,
                        res,
                        Some(format!(
                            "Synced provider \"{t_name}\" across {total} connected server{}.",
                            if total == 1 { "" } else { "s" }
                        )),
                        false,
                        cx,
                    );
                },
                cx,
            );
        }
    }
}

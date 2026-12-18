use super::helpers::*;
use super::ui_kit::{icon_btn_hover, pill_switch, settings_card};
use super::*;
use crate::environments::{EnvConnectionStatus, RouteHealth};
use crate::icons::{Icon, icon, icon_rotated};
use gpui::{Context, FontWeight, MouseButton, SharedString, div, prelude::*, px, rgb, rgba};

impl DiveApp {
    /// Target Server Switcher Bar shown at the top of all server-scoped Settings tabs
    /// (`Providers`, `Execution`, `Mesh`, `Access`) so the user can inspect and manage
    /// Local and every connected remote `dive-server` from one place.
    pub(super) fn render_settings_target_server_bar(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let target_id = self.settings_target_env_id.clone();
        let target_st = self.env_live_state(&target_id);
        let target_online = target_st.is_some_and(|s| s.status.is_connected())
            || (target_id == self.active_env_id && self.daemon_online);
        let target_err = target_st.and_then(|s| match &s.status {
            EnvConnectionStatus::Error(e) => Some(e.clone()),
            _ => None,
        });

        let mut pills = div().flex().flex_row().flex_wrap().items_center().gap_1p5();
        for env in &self.env_store.environments {
            let sel = env.id == target_id;
            let st = self.env_states.get(&env.id);
            let online = st.is_some_and(|s| s.status.is_connected())
                || (env.id == self.active_env_id && self.daemon_online);
            let is_err = st.is_some_and(|s| matches!(s.status, EnvConnectionStatus::Error(_)));
            let dot = if online {
                theme.success
            } else if is_err {
                theme.error
            } else {
                theme.warning
            };
            let route_suffix = if !env.is_local {
                self.active_route_summary(&env.id).map(|(lbl, rtt)| match rtt {
                    Some(ms) => format!("{lbl} · {ms}ms"),
                    None => lbl,
                })
            } else {
                None
            };
            let eid = env.id.clone();
            pills = pills.child(
                div()
                    .id(SharedString::from(format!("settings-srv-pill-{}", env.id)))
                    .px_2p5()
                    .py_1()
                    .rounded_lg()
                    .cursor_pointer()
                    .bg(if sel {
                        rgb(theme.accent_surface)
                    } else {
                        rgb(theme.surface_raised)
                    })
                    .border_1()
                    .border_color(if sel {
                        rgb(theme.accent)
                    } else {
                        rgb(theme.border)
                    })
                    .hover(move |s| {
                        s.bg(if sel {
                            rgb(theme.accent_surface)
                        } else {
                            rgb(theme.row_hover)
                        })
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.select_settings_target_env(eid.clone(), cx)
                        }),
                    )
                    .child(div().size(px(6.5)).rounded_full().bg(rgb(dot)))
                    .child(icon(
                        if env.is_local {
                            Icon::Laptop
                        } else {
                            Icon::Server
                        },
                        12.0,
                        if sel { theme.accent } else { theme.text_muted },
                    ))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(if sel {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if sel {
                                rgb(theme.text)
                            } else {
                                rgb(theme.text_secondary)
                            })
                            .child(env.name.clone()),
                    )
                    .when_some(route_suffix, |el, rs| {
                        el.child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(theme.text_muted))
                                .child(rs),
                        )
                    }),
            );
        }

        let target_retry = target_id.clone();
        let target_sync = target_id.clone();
        let target_env_name = self.env_display_name(&target_id);

        div()
            .p_3()
            .rounded_xl()
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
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
                            .gap_1p5()
                            .child(icon(Icon::Server, 12.5, theme.text_muted))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text_muted))
                                    .child("Managing Server"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("settings-srv-add-btn")
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(theme.surface_raised))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.text_secondary))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.set_settings_open(
                                                Some(SettingsTab::Environments),
                                                cx,
                                            );
                                            this.start_add_remote_env_form(w, cx);
                                        }),
                                    )
                                    .child(icon(Icon::Plus, 11.0, theme.text_muted))
                                    .child("Add Server"),
                            )
                            .child(
                                icon_btn_hover("settings-srv-refresh", 22.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.sync_environment(target_sync.clone(), cx);
                                        }),
                                    )
                                    .child(icon(Icon::RefreshCw, 11.5, theme.text_muted)),
                            ),
                    ),
            )
            .child(pills)
            .when(!target_online, |el| {
                el.child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded_lg()
                        .bg(rgb(theme.error_surface))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.0))
                                .text_color(rgb(theme.error))
                                .child(match target_err {
                                    Some(e) => format!("{target_env_name} offline: {e}"),
                                    None => format!("{target_env_name} is currently offline."),
                                }),
                        )
                        .child(
                            div()
                                .id("settings-srv-reconnect")
                                .flex_shrink_0()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(rgb(theme.surface_raised))
                                .border_1()
                                .border_color(rgb(theme.border))
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .cursor_pointer()
                                .text_size(px(10.5))
                                .text_color(rgb(theme.text))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.connect_environment(target_retry.clone(), cx);
                                    }),
                                )
                                .child("Reconnect"),
                        ),
                )
            })
    }

    /// Full T3-style Environments & Multi-Route manager in Settings.
    pub(super) fn render_settings_environments(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;

        // 1. Server list cards
        let mut env_cards = div().flex().flex_col().gap_2();
        for env in &self.env_store.environments {
            let is_workspace = env.id == self.active_env_id;
            let is_selected = env.id == self.selected_env_in_settings;
            let st = self.env_states.get(&env.id);
            let online = st.is_some_and(|s| s.status.is_connected())
                || (is_workspace && self.daemon_online);
            let is_err = st.is_some_and(|s| matches!(s.status, EnvConnectionStatus::Error(_)));
            let probing = self.probing_env_routes.contains(&env.id);
            let dot = if online {
                theme.success
            } else if is_err {
                theme.error
            } else {
                theme.warning
            };
            let route_summary = self
                .active_route_summary(&env.id)
                .map(|(lbl, rtt)| match rtt {
                    Some(ms) if !env.is_local => format!("Active route: {lbl} ({ms}ms)"),
                    _ if !env.is_local => format!("Active route: {lbl}"),
                    _ => "Local Unix Socket".into(),
                })
                .unwrap_or_else(|| {
                    if let Some(EnvConnectionStatus::Error(e)) = st.map(|s| &s.status) {
                        format!("Offline: {e}")
                    } else if env.is_local {
                        "Local daemon starting…".into()
                    } else {
                        "Disconnected".into()
                    }
                });
            let prov_summary = st
                .and_then(|s| s.runtime_settings.as_ref())
                .map(|rt| {
                    format!(
                        "{} provider{} · {}",
                        rt.providers.len(),
                        if rt.providers.len() == 1 { "" } else { "s" },
                        rt.active_model
                    )
                })
                .or_else(|| {
                    is_workspace.then(|| {
                        format!(
                            "{} provider{} · {}",
                            self.runtime_settings.providers.len(),
                            if self.runtime_settings.providers.len() == 1 {
                                ""
                            } else {
                                "s"
                            },
                            self.runtime_settings.active_model
                        )
                    })
                });
            let mode_lbl = if env.is_local {
                "Local"
            } else if env.preferred_route_id.is_some() {
                "Pinned route"
            } else {
                "Auto failover"
            };

            let eid_sel = env.id.clone();
            let eid_use = env.id.clone();
            let eid_prov = env.id.clone();
            let eid_probe = env.id.clone();
            let eid_conn = env.id.clone();
            let eid_edit = env.id.clone();
            let eid_del = env.id.clone();
            let eid_ssh_setup = env.id.clone();
            let has_ssh_route = env
                .routes
                .iter()
                .any(|r| matches!(r.kind, RouteKind::SshTunnel { .. }));
            let is_local = env.is_local;

            env_cards = env_cards.child(
                div()
                    .id(SharedString::from(format!("env-card-{}", env.id)))
                    .p_3()
                    .rounded_xl()
                    .cursor_pointer()
                    .bg(if is_selected {
                        rgb(theme.surface_raised)
                    } else {
                        rgb(theme.surface)
                    })
                    .border_1()
                    .border_color(if is_selected {
                        rgb(theme.accent)
                    } else if is_workspace {
                        rgb(theme.border_strong)
                    } else {
                        rgb(theme.border)
                    })
                    .flex()
                    .flex_col()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.selected_env_in_settings = eid_sel.clone();
                            this.settings_target_env_id = eid_sel.clone();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child(div().size(px(7.0)).rounded_full().bg(rgb(dot)))
                                    .child(icon(
                                        if is_local {
                                            Icon::Laptop
                                        } else {
                                            Icon::Server
                                        },
                                        13.5,
                                        if is_selected {
                                            theme.accent
                                        } else {
                                            theme.text_muted
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme.text))
                                            .child(env.name.clone()),
                                    )
                                    .when(is_workspace, |el| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(theme.accent_surface))
                                                .text_size(px(10.0))
                                                .text_color(rgb(theme.accent))
                                                .child("Workspace"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(rgb(theme.row_active))
                                            .text_size(px(10.0))
                                            .text_color(rgb(theme.text_muted))
                                            .child(format!(
                                                "{} route{} · {mode_lbl}",
                                                env.routes.len(),
                                                if env.routes.len() == 1 { "" } else { "s" }
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .when(!is_workspace, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "env-use-{}",
                                                    env.id
                                                )))
                                                .px_2()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(theme.row_active))
                                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                .cursor_pointer()
                                                .text_size(px(11.0))
                                                .text_color(rgb(theme.text))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.switch_active_environment(
                                                            eid_use.clone(),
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
                                                "env-prov-{}",
                                                env.id
                                            )))
                                            .px_2()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(rgb(theme.surface_raised))
                                            .border_1()
                                            .border_color(rgb(theme.border))
                                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                                            .cursor_pointer()
                                            .text_size(px(11.0))
                                            .text_color(rgb(theme.text_secondary))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.set_settings_open(
                                                        Some(SettingsTab::Providers),
                                                        cx,
                                                    );
                                                    this.select_settings_target_env(
                                                        eid_prov.clone(),
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child("Providers"),
                                    )
                                    .child(
                                        icon_btn_hover(
                                            format!("env-probe-{}", env.id),
                                            24.0,
                                            theme.row_hover,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.probe_env_routes(eid_probe.clone(), cx);
                                            }),
                                        )
                                        .child(if probing {
                                            icon_rotated(Icon::Loader, 12.0, theme.accent, spin_rad)
                                        } else {
                                            icon(Icon::Wifi, 12.0, theme.text_muted)
                                        }),
                                    )
                                    .when(!is_local, |el| {
                                        let conn_lbl = if online { "Disconnect" } else { "Connect" };
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "env-conn-{}",
                                                    env.id
                                                )))
                                                .px_2()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(theme.surface_raised))
                                                .border_1()
                                                .border_color(rgb(theme.border))
                                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                .cursor_pointer()
                                                .text_size(px(11.0))
                                                .text_color(if online {
                                                    rgb(theme.text_muted)
                                                } else {
                                                    rgb(theme.accent)
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        if online {
                                                            this.disconnect_environment(
                                                                eid_conn.clone(),
                                                                cx,
                                                            );
                                                        } else {
                                                            this.connect_environment(
                                                                eid_conn.clone(),
                                                                cx,
                                                            );
                                                        }
                                                    }),
                                                )
                                                .child(conn_lbl),
                                        )
                                        .when(has_ssh_route, |el2| {
                                            el2.child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "env-ssh-setup-{}",
                                                        env.id
                                                    )))
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_md()
                                                    .bg(rgb(theme.surface_raised))
                                                    .border_1()
                                                    .border_color(rgb(theme.border))
                                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                    .cursor_pointer()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(theme.text_secondary))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.rerun_ssh_setup_for_env(
                                                                eid_ssh_setup.clone(),
                                                                true,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child("Re-setup"),
                                            )
                                        })
                                        .child(
                                            icon_btn_hover(
                                                format!("env-edit-{}", env.id),
                                                24.0,
                                                theme.row_hover,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, w, cx| {
                                                    cx.stop_propagation();
                                                    this.start_edit_remote_env_form(
                                                        eid_edit.clone(),
                                                        w,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(icon(Icon::Pencil, 12.0, theme.text_muted)),
                                        )
                                        .child(
                                            icon_btn_hover(
                                                format!("env-del-{}", env.id),
                                                24.0,
                                                theme.error_surface,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.delete_remote_environment(
                                                        eid_del.clone(),
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(icon(Icon::Trash, 12.0, theme.error)),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(if is_err {
                                        rgb(theme.error)
                                    } else {
                                        rgb(theme.text_muted)
                                    })
                                    .child(route_summary),
                            )
                            .when_some(prov_summary, |el, ps| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.text_faint))
                                        .child(ps),
                                )
                            }),
                    ),
            );
        }

        // 2. Selected environment Multi-Route editor
        let selected_env = self
            .env_store
            .get(&self.selected_env_in_settings)
            .cloned()
            .unwrap_or_else(|| self.env_store.active().clone());
        let sel_id = selected_env.id.clone();
        let sel_state = self.env_states.get(&sel_id);
        let sel_probing = self.probing_env_routes.contains(&sel_id);
        let mut sorted_routes = selected_env.routes.clone();
        sorted_routes.sort_by_key(|r| r.priority);

        let mut route_rows = div().flex().flex_col().gap_1p5();
        if sorted_routes.is_empty() {
            route_rows = route_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("No routes configured yet. Add a TCP, SSH Tunnel, or Ocean P2P route below."),
            );
        } else {
            let route_len = sorted_routes.len();
            for (idx, route) in sorted_routes.iter().enumerate() {
                let is_active_route = sel_state
                    .and_then(|s| s.active_route_id.as_deref())
                    == Some(route.id.as_str());
                let is_pinned = selected_env.preferred_route_id.as_deref()
                    == Some(route.id.as_str());
                let health = sel_state
                    .and_then(|s| s.route_health.get(&route.id))
                    .cloned()
                    .unwrap_or(RouteHealth::Unknown);
                let health_el: gpui::AnyElement = if !route.enabled {
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(theme.text_faint))
                        .child("Disabled")
                        .into_any_element()
                } else {
                    match &health {
                        RouteHealth::Reachable { latency_ms } => div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(div().size(px(6.0)).rounded_full().bg(rgb(theme.success)))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.success))
                                    .child(format!("{latency_ms}ms")),
                            )
                            .into_any_element(),
                        RouteHealth::Probing => div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(icon_rotated(Icon::Loader, 11.0, theme.accent, spin_rad))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.accent))
                                    .child("Testing…"),
                            )
                            .into_any_element(),
                        RouteHealth::Unreachable { .. } => div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(div().size(px(6.0)).rounded_full().bg(rgb(theme.error)))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.error))
                                    .child("Unreachable"),
                            )
                            .into_any_element(),
                        RouteHealth::Unknown => div()
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_faint))
                            .child("Untested")
                            .into_any_element(),
                    }
                };
                let unreachable_detail = match &health {
                    RouteHealth::Unreachable { error } => Some(error.clone()),
                    _ => None,
                };

                let eid_pin = sel_id.clone();
                let rid_pin = route.id.clone();
                let eid_up = sel_id.clone();
                let rid_up = route.id.clone();
                let eid_dn = sel_id.clone();
                let rid_dn = route.id.clone();
                let eid_tog = sel_id.clone();
                let rid_tog = route.id.clone();
                let eid_del = sel_id.clone();
                let rid_del = route.id.clone();

                route_rows = route_rows.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(theme.surface_raised))
                        .border_1()
                        .border_color(if is_active_route {
                            rgb(theme.accent)
                        } else {
                            rgb(theme.border)
                        })
                        .opacity(if route.enabled { 1.0 } else { 0.58 })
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
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .flex_wrap()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgb(theme.row_active))
                                                .text_size(px(10.0))
                                                .text_color(rgb(theme.text_faint))
                                                .child(format!("#{}", idx + 1)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.text))
                                                .child(route.label.clone()),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(theme.accent_surface))
                                                .text_size(px(10.0))
                                                .text_color(rgb(theme.accent))
                                                .child(route.kind.badge_label()),
                                        )
                                        .when(is_active_route, |el| {
                                            el.child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded_md()
                                                    .bg(rgb(if theme.is_dark {
                                                        0x064e3b
                                                    } else {
                                                        0xd1fae5
                                                    }))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(theme.success))
                                                    .child("Active"),
                                            )
                                        })
                                        .child(health_el),
                                )
                                .when(!selected_env.is_local, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "route-pin-{}",
                                                        route.id
                                                    )))
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_md()
                                                    .cursor_pointer()
                                                    .bg(if is_pinned {
                                                        rgb(theme.accent_surface)
                                                    } else {
                                                        rgba(0x00000000)
                                                    })
                                                    .border_1()
                                                    .border_color(if is_pinned {
                                                        rgb(theme.accent)
                                                    } else {
                                                        rgb(theme.border)
                                                    })
                                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                    .text_size(px(10.5))
                                                    .text_color(if is_pinned {
                                                        rgb(theme.accent)
                                                    } else {
                                                        rgb(theme.text_muted)
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            let next = if is_pinned {
                                                                None
                                                            } else {
                                                                Some(rid_pin.clone())
                                                            };
                                                            this.set_preferred_route(
                                                                eid_pin.clone(),
                                                                next,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child(if is_pinned { "Pinned" } else { "Pin" }),
                                            )
                                            .when(idx > 0, |el2| {
                                                el2.child(
                                                    icon_btn_hover(
                                                        format!("route-up-{}", route.id),
                                                        22.0,
                                                        theme.row_hover,
                                                    )
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.move_route_priority(
                                                                eid_up.clone(),
                                                                rid_up.clone(),
                                                                -1,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child(icon(
                                                        Icon::ArrowUp,
                                                        11.0,
                                                        theme.text_muted,
                                                    )),
                                                )
                                            })
                                            .when(idx + 1 < route_len, |el2| {
                                                el2.child(
                                                    icon_btn_hover(
                                                        format!("route-dn-{}", route.id),
                                                        22.0,
                                                        theme.row_hover,
                                                    )
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.move_route_priority(
                                                                eid_dn.clone(),
                                                                rid_dn.clone(),
                                                                1,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child(icon(
                                                        Icon::ArrowDown,
                                                        11.0,
                                                        theme.text_muted,
                                                    )),
                                                )
                                            })
                                            .child(
                                                pill_switch(
                                                    format!("route-en-{}", route.id),
                                                    route.enabled,
                                                    theme,
                                                )
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.toggle_route_enabled(
                                                            eid_tog.clone(),
                                                            rid_tog.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                ),
                                            )
                                            .child(
                                                icon_btn_hover(
                                                    format!("route-del-{}", route.id),
                                                    22.0,
                                                    theme.error_surface,
                                                )
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.remove_route_from_env(
                                                            eid_del.clone(),
                                                            rid_del.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(icon(Icon::Trash, 11.5, theme.error)),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.0))
                                .text_color(rgb(theme.text_muted))
                                .child(route.kind.endpoint_summary()),
                        )
                        .when_some(unreachable_detail, |el, err_msg| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.error))
                                    .child(err_msg),
                            )
                        }),
                );
            }
        }

        let sel_probe_id = sel_id.clone();
        let sel_auto_id = sel_id.clone();
        let route_kind = self.adding_route_kind;
        let show_route_extra = !matches!(route_kind, RouteKindChoice::Tcp);
        let make_route_kind_strip = |prefix: &'static str, cx: &mut Context<Self>| {
            div()
                .p_0p5()
                .rounded_lg()
                .bg(rgb(theme.surface_raised))
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_row()
                .gap_0p5()
                .children(RouteKindChoice::ALL.into_iter().map(|rk| {
                    let active = route_kind == rk;
                    div()
                        .id(SharedString::from(format!("{prefix}-{}", rk.label())))
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if active {
                            rgb(theme.row_active)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(move |s| {
                            s.bg(if active {
                                rgb(theme.row_active)
                            } else {
                                rgb(theme.row_hover)
                            })
                        })
                        .text_xs()
                        .font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if active {
                            rgb(theme.text)
                        } else {
                            rgb(theme.text_muted)
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| this.set_adding_route_kind(rk, cx)),
                        )
                        .child(rk.label())
                }))
        };
        let route_kind_strip_new = make_route_kind_strip("rk-new", cx);
        let route_kind_strip_add = make_route_kind_strip("rk-add", cx);

        let connect_mode = self.connect_server_mode;
        let editing_existing = self.editing_remote_env_id.is_some();
        let ssh_running = self.ssh_setup_running;
        let mode_strip = div()
            .p_0p5()
            .rounded_lg()
            .bg(rgb(theme.surface_raised))
            .border_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_row()
            .gap_0p5()
            .children(ConnectServerMode::ALL.into_iter().map(|m| {
                let active = connect_mode == m;
                div()
                    .id(SharedString::from(format!("conn-mode-{}", m.label())))
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if active {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| {
                        s.bg(if active {
                            rgb(theme.row_active)
                        } else {
                            rgb(theme.row_hover)
                        })
                    })
                    .text_xs()
                    .font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active {
                        rgb(theme.text)
                    } else {
                        rgb(theme.text_muted)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, w, cx| this.set_connect_server_mode(m, w, cx)),
                    )
                    .child(m.label())
            }));

        let connect_subtitle = match connect_mode {
            ConnectServerMode::SshAutoSetup => {
                "Connect via SSH and automatically deploy, start, and pair dive-server on the remote machine."
            }
            ConnectServerMode::PairUri => {
                "Connect to an already-running dive-server via its `dive-env://` URI or direct `host:7420` (non-SSH, no remote setup)."
            }
            ConnectServerMode::Manual => {
                "Manually configure a remote server's name, auth token, and primary route without automatic setup."
            }
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            // Connect Remote Server card (SSH Auto-Setup | Pair URI | Manual)
            .child(
                settings_card(theme)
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
                                            .text_color(rgb(theme.text))
                                            .child("Connect Remote Dive Server"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(theme.text_muted))
                                            .child(connect_subtitle),
                                    ),
                            )
                            .child(mode_strip),
                    )
                    // Mode 1: SSH (Auto-Setup)
                    .when(connect_mode == ConnectServerMode::SshAutoSetup, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2p5()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child("SSH Target"),
                                        )
                                        .child(self.ssh_target_input.clone()),
                                )
                                .child(
                                    div()
                                        .w(px(190.0))
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child("Server Name (optional)"),
                                        )
                                        .when(!editing_existing, |el2| {
                                            el2.child(self.env_name_input.clone())
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2p5()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child("SSH Identity File (optional)"),
                                        )
                                        .child(self.ssh_key_input.clone()),
                                )
                                .child(
                                    div()
                                        .w(px(110.0))
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child("Remote Port"),
                                        )
                                        .child(self.ssh_port_input.clone()),
                                ),
                        )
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
                                        .gap_2()
                                        .child(
                                            pill_switch(
                                                "ssh-force-reinstall",
                                                self.ssh_setup_force_reinstall,
                                                theme,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.ssh_setup_force_reinstall =
                                                        !this.ssh_setup_force_reinstall;
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child("Force update / rebuild remote dive binary"),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("ssh-auto-setup-btn")
                                        .flex_shrink_0()
                                        .px_3p5()
                                        .py_1p5()
                                        .rounded_lg()
                                        .bg(rgb(if ssh_running { 0x1d4ed8 } else { 0x2563eb }))
                                        .hover(|s| s.bg(rgb(0x3b82f6)))
                                        .cursor_pointer()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(0xffffff))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, w, cx| {
                                                this.start_ssh_auto_setup_from_form(w, cx)
                                            }),
                                        )
                                        .child(if ssh_running {
                                            icon_rotated(Icon::Loader, 12.5, 0xffffff, spin_rad)
                                        } else {
                                            icon(Icon::Terminal, 12.5, 0xffffff)
                                        })
                                        .child(if ssh_running {
                                            "Setting up remote…"
                                        } else {
                                            "Setup & Connect"
                                        }),
                                ),
                        )
                        .when_some(self.ssh_setup_progress.clone(), |el2, prog| {
                            el2.child(
                                div()
                                    .p_2p5()
                                    .rounded_lg()
                                    .bg(rgb(theme.accent_surface))
                                    .border_1()
                                    .border_color(rgb(theme.accent))
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(icon_rotated(
                                                Icon::Loader,
                                                12.0,
                                                theme.accent,
                                                spin_rad,
                                            ))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.text))
                                                    .child(format!(
                                                        "Step {}/{}: {}",
                                                        prog.step, prog.total_steps, prog.message
                                                    )),
                                            ),
                                    )
                                    .when_some(prog.detail, |el3, det| {
                                        el3.child(
                                            div()
                                                .pl_4()
                                                .truncate()
                                                .text_size(px(10.5))
                                                .text_color(rgb(theme.text_muted))
                                                .child(det),
                                        )
                                    }),
                            )
                        })
                        .when_some(self.ssh_setup_error.clone(), |el2, err_msg| {
                            el2.child(
                                div()
                                    .p_2p5()
                                    .rounded_lg()
                                    .bg(rgb(theme.error_surface))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .text_xs()
                                    .text_color(rgb(theme.error))
                                    .child(err_msg),
                            )
                        })
                    })
                    // Mode 2: Pair URI (non-SSH, zero auto-setup)
                    .when(connect_mode == ConnectServerMode::PairUri, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(self.env_pair_uri_input.clone()),
                                )
                                .child(
                                    div()
                                        .id("env-import-uri-btn")
                                        .flex_shrink_0()
                                        .px_3()
                                        .py_1p5()
                                        .rounded_lg()
                                        .bg(rgb(0x2563eb))
                                        .hover(|s| s.bg(rgb(0x3b82f6)))
                                        .cursor_pointer()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(0xffffff))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, w, cx| {
                                                this.import_pairing_uri_from_input(w, cx)
                                            }),
                                        )
                                        .child(icon(Icon::Link, 12.5, 0xffffff))
                                        .child("Import & Connect"),
                                ),
                        )
                    })
                    // Mode 3: Manual server + route setup
                    .when(
                        connect_mode == ConnectServerMode::Manual && !editing_existing,
                        |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(theme.text_muted))
                                                    .child("Server Name"),
                                            )
                                            .child(self.env_name_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(theme.text_muted))
                                                    .child("Auth Token (from `dive remote token`)"),
                                            )
                                            .child(self.env_token_input.clone()),
                                    ),
                            )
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
                                            .text_color(rgb(theme.text_muted))
                                            .child("Primary Route Type"),
                                    )
                                    .child(route_kind_strip_new),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .w(px(160.0))
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(theme.text_muted))
                                                    .child("Route Label"),
                                            )
                                            .child(self.env_route_label_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(theme.text_muted))
                                                    .child(match route_kind {
                                                        RouteKindChoice::Tcp => "Host:Port",
                                                        RouteKindChoice::SshTunnel => "SSH Target",
                                                        RouteKindChoice::OceanP2p => "WhaleId",
                                                    }),
                                            )
                                            .child(self.env_route_addr_input.clone()),
                                    ),
                            )
                            .when(show_route_extra, |el3| {
                                el3.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child(match route_kind {
                                                    RouteKindChoice::SshTunnel => {
                                                        "Remote Dive TCP Port"
                                                    }
                                                    RouteKindChoice::OceanP2p => {
                                                        "Island Relay URLs (optional)"
                                                    }
                                                    RouteKindChoice::Tcp => "",
                                                }),
                                        )
                                        .child(self.env_route_extra_input.clone()),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_end()
                                    .child(
                                        div()
                                            .id("env-form-save")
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
                                                cx.listener(|this, _, w, cx| {
                                                    this.save_remote_env_form(w, cx)
                                                }),
                                            )
                                            .child("Save & Connect"),
                                    ),
                            )
                        },
                    ),
            )
            // Edit existing remote server metadata card
            .when(editing_existing, |el| {
                el.child(
                    settings_card(theme)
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
                                        .text_color(rgb(theme.text))
                                        .child("Edit Remote Server"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .id("env-edit-cancel")
                                                .px_2p5()
                                                .py_1()
                                                .rounded_md()
                                                .bg(rgb(theme.surface_raised))
                                                .border_1()
                                                .border_color(rgb(theme.border))
                                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                .cursor_pointer()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.editing_remote_env_id = None;
                                                        cx.notify();
                                                    }),
                                                )
                                                .child("Cancel"),
                                        )
                                        .child(
                                            div()
                                                .id("env-edit-save")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .bg(rgb(0x2563eb))
                                                .hover(|s| s.bg(rgb(0x3b82f6)))
                                                .cursor_pointer()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(0xffffff))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, w, cx| {
                                                        this.save_remote_env_form(w, cx)
                                                    }),
                                                )
                                                .child("Save Changes"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2p5()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child("Server Name"),
                                        )
                                        .child(self.env_name_input.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .child("Auth Token (leave blank to keep current)"),
                                        )
                                        .child(self.env_token_input.clone()),
                                ),
                        ),
                )
            })
            // Configured environments list
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme.text))
                            .child(format!(
                                "Environments ({})",
                                self.env_store.environments.len()
                            )),
                    )
                    .child(env_cards),
            )
            // Multi-Route panel for the selected environment
            .child(
                settings_card(theme)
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
                                            .text_color(rgb(theme.text))
                                            .child(format!("Routes · {}", selected_env.name)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(theme.text_muted))
                                            .child(if selected_env.is_local {
                                                "Local desktop daemon over Unix domain socket."
                                            } else {
                                                "Dive automatically tries enabled routes in priority order and fails over seamlessly (e.g. LAN → Tailscale → SSH → Ocean P2P)."
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .when(
                                        !selected_env.is_local
                                            && selected_env.preferred_route_id.is_some(),
                                        |el| {
                                            el.child(
                                                div()
                                                    .id("routes-reset-auto")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_md()
                                                    .bg(rgb(theme.surface_raised))
                                                    .border_1()
                                                    .border_color(rgb(theme.border))
                                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                    .cursor_pointer()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(theme.text_secondary))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.set_preferred_route(
                                                                sel_auto_id.clone(),
                                                                None,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child("Use Auto"),
                                            )
                                        },
                                    )
                                    .child(
                                        div()
                                            .id("routes-test-all-btn")
                                            .px_2p5()
                                            .py_1()
                                            .rounded_md()
                                            .bg(rgb(theme.surface_raised))
                                            .border_1()
                                            .border_color(rgb(theme.border))
                                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                                            .cursor_pointer()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(11.0))
                                            .text_color(if sel_probing {
                                                rgb(theme.accent)
                                            } else {
                                                rgb(theme.text_secondary)
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.probe_env_routes(
                                                        sel_probe_id.clone(),
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(if sel_probing {
                                                icon_rotated(
                                                    Icon::Loader,
                                                    11.5,
                                                    theme.accent,
                                                    spin_rad,
                                                )
                                            } else {
                                                icon(Icon::Wifi, 11.5, theme.text_muted)
                                            })
                                            .child(if sel_probing {
                                                "Probing…"
                                            } else {
                                                "Test All Routes"
                                            }),
                                    ),
                            ),
                    )
                    .child(route_rows)
                    .when(
                        !selected_env.is_local && connect_mode != ConnectServerMode::Manual,
                        |el| {
                        el.child(
                            div()
                                .pt_2()
                                .border_t_1()
                                .border_color(rgb(theme.border_subtle))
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
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.text))
                                                .child("Add Fallback / Alternate Route"),
                                        )
                                        .child(route_kind_strip_add),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(140.0))
                                                .flex_shrink_0()
                                                .child(self.env_route_label_input.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(self.env_route_addr_input.clone()),
                                        )
                                        .child(
                                            div()
                                                .id("add-route-submit-btn")
                                                .flex_shrink_0()
                                                .px_3()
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
                                                    cx.listener(|this, _, w, cx| {
                                                        this.add_route_to_selected_env(w, cx)
                                                    }),
                                                )
                                                .child("Add Route"),
                                        ),
                                )
                                .when(show_route_extra, |el2| {
                                    el2.child(self.env_route_extra_input.clone())
                                }),
                        )
                    }),
            )
    }
}

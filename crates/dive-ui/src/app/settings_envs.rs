use super::helpers::*;
use super::ui_kit::{icon_btn_hover, pill_switch};
use super::*;
use crate::environments::{EnvConnectionStatus, RouteHealth};
use crate::icons::{Icon, icon, icon_rotated};
use gpui::{Context, FontWeight, MouseButton, SharedString, div, prelude::*, px, rgb, rgba};

/// Human-readable primary transport label for an environment row, modeled after T3 Code's
/// `environmentTransportLabel` (e.g. `This machine`, `SSH dev-cpu`, `via Tailscale`).
fn transport_label(env: &EnvironmentConfig, active_route_id: Option<&str>) -> String {
    if env.is_local {
        return "This machine".to_string();
    }
    let active = active_route_id.and_then(|rid| env.routes.iter().find(|r| r.id == rid));
    if env.routes.len() > 1 {
        if let Some(r) = active {
            return format!("via {}", r.label);
        }
        if let Some(first) = env.routes.first() {
            return first.label.clone();
        }
    }
    let primary = active.or_else(|| env.routes.first());
    match primary.map(|r| &r.kind) {
        Some(RouteKind::SshTunnel { target, .. }) => format!("SSH {target}"),
        Some(RouteKind::Tcp { address }) => address.clone(),
        Some(RouteKind::OceanP2p { whale_id, .. }) => {
            let short: String = whale_id.0.chars().take(10).collect();
            format!("Ocean {short}…")
        }
        Some(RouteKind::LocalSocket { .. }) => "This machine".to_string(),
        None => "No route".to_string(),
    }
}

impl DiveApp {
    /// Quiet, low-chrome target environment scope strip shown at the top of server-scoped
    /// Settings tabs (`Providers`, `Execution`, `Mesh`, `Access`).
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

        let mut seg = div()
            .p_0p5()
            .rounded_lg()
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_0p5();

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
                theme.text_faint
            };
            let eid = env.id.clone();
            seg = seg.child(
                div()
                    .id(SharedString::from(format!("settings-srv-pill-{}", env.id)))
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if sel {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| {
                        s.bg(if sel {
                            rgb(theme.row_active)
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
                    .child(div().size(px(5.5)).rounded_full().bg(rgb(dot)))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(if sel {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if sel {
                                rgb(theme.text)
                            } else {
                                rgb(theme.text_muted)
                            })
                            .child(env.name.clone()),
                    ),
            );
        }

        let target_retry = target_id.clone();
        let target_sync = target_id.clone();
        let target_env_name = self.env_display_name(&target_id);

        div()
            .pb_3p5()
            .border_b_1()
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
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2p5()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .child("Environment"),
                            )
                            .child(seg),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id("settings-srv-add-btn")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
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
                                    .child(icon(Icon::Plus, 11.5, theme.text_muted))
                                    .child("Add"),
                            )
                            .child(
                                icon_btn_hover("settings-srv-refresh", 24.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.sync_environment(target_sync.clone(), cx);
                                        }),
                                    )
                                    .child(icon(Icon::RefreshCw, 12.0, theme.text_muted)),
                            ),
                    ),
            )
            .when(!target_online, |el| {
                el.child(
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
                                .text_xs()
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
                                .border_1()
                                .border_color(rgb(theme.border))
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(theme.text_secondary))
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

    /// Clean, T3-inspired Environments management view:
    /// - Single `SettingsGroup` container with 1px hairline row dividers
    /// - Quiet `EnvironmentRow` layout (icon + name/subtitle + compact `Use`/Switch/`⋯` controls)
    /// - Folded-by-default inline `Routes ▸` drawer with flat hairline-divided route rows
    /// - Dedicated `Add Environment` / `Add Route` / `Edit` modal dialog
    pub(super) fn render_settings_environments(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;

        let mut rows = div()
            .rounded_xl()
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_col();

        for (env_idx, env) in self.env_store.environments.iter().enumerate() {
            let is_local = env.is_local;
            let is_workspace = env.id == self.active_env_id;
            let st = self.env_states.get(&env.id);
            let online = st.is_some_and(|s| s.status.is_connected())
                || (is_workspace && self.daemon_online);
            let is_connecting =
                st.is_some_and(|s| matches!(s.status, EnvConnectionStatus::Connecting));
            let err_msg = st.and_then(|s| match &s.status {
                EnvConnectionStatus::Error(e) => Some(e.clone()),
                _ => None,
            });
            let enabled = is_local || env.auto_connect;
            let dimmed = !enabled;
            let active_route_id = st.and_then(|s| s.active_route_id.as_deref());
            let active_rtt = self.active_route_summary(&env.id).and_then(|(_, rtt)| rtt);

            let status_text = if !enabled {
                "Off".to_string()
            } else if online {
                match active_rtt {
                    Some(ms) if !is_local => format!("Connected ({ms}ms)"),
                    _ => "Connected".to_string(),
                }
            } else if is_connecting {
                "Connecting…".to_string()
            } else if let Some(ref err) = err_msg {
                format!("Connection failed: {err}")
            } else if is_local {
                "Starting…".to_string()
            } else {
                "Not connected".to_string()
            };
            let status_is_error = enabled && !online && !is_connecting && err_msg.is_some();

            let transport = transport_label(env, active_route_id);
            let subtitle_left = format!("{transport} · {status_text}");

            let route_count = env.routes.len();
            let routes_open = !is_local && self.expanded_env_routes.contains(&env.id);
            let routes_toggle_label = if route_count <= 1 {
                "Routes".to_string()
            } else {
                format!("{route_count} routes")
            };

            let eid_use = env.id.clone();
            let eid_toggle_routes = env.id.clone();
            let eid_switch = env.id.clone();
            let eid_menu = env.id.clone();
            let eid_add_route = env.id.clone();
            let eid_probe = env.id.clone();
            let probing = self.probing_env_routes.contains(&env.id);

            // Folded-by-default inline routes drawer (T3 `EnvironmentRoutesList` style)
            let routes_detail = if routes_open {
                let mut sorted_routes = env.routes.clone();
                sorted_routes.sort_by_key(|r| r.priority);
                let route_len = sorted_routes.len();

                let mut list = div().flex().flex_col();
                for (r_idx, route) in sorted_routes.iter().enumerate() {
                    let is_in_use = active_route_id == Some(route.id.as_str()) && online;
                    let health = st
                        .and_then(|s| s.route_health.get(&route.id))
                        .cloned()
                        .unwrap_or(RouteHealth::Unknown);
                    let r_err = match &health {
                        RouteHealth::Unreachable { error } => Some(error.clone()),
                        _ => None,
                    };

                    let eid_up = env.id.clone();
                    let rid_up = route.id.clone();
                    let eid_dn = env.id.clone();
                    let rid_dn = route.id.clone();
                    let eid_del = env.id.clone();
                    let rid_del = route.id.clone();

                    let status_chip: Option<gpui::AnyElement> = if is_in_use {
                        Some(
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
                                        .bg(rgb(if theme.is_dark { 0x052e16 } else { 0xdcfce7 }))
                                        .text_size(px(10.0))
                                        .text_color(rgb(theme.success))
                                        .child("In use"),
                                )
                                .when_some(
                                    match health {
                                        RouteHealth::Reachable { latency_ms } => Some(latency_ms),
                                        _ => active_rtt,
                                    },
                                    |el, ms| {
                                        el.child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(rgb(theme.text_muted))
                                                .child(format!("{ms}ms")),
                                        )
                                    },
                                )
                                .into_any_element(),
                        )
                    } else {
                        match &health {
                            RouteHealth::Probing => Some(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(icon_rotated(
                                        Icon::Loader,
                                        10.5,
                                        theme.text_muted,
                                        spin_rad,
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(theme.text_muted))
                                            .child("Testing…"),
                                    )
                                    .into_any_element(),
                            ),
                            RouteHealth::Reachable { latency_ms } => Some(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.text_muted))
                                    .child(format!("{latency_ms}ms"))
                                    .into_any_element(),
                            ),
                            RouteHealth::Unreachable { .. } => Some(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(theme.error_surface))
                                    .text_size(px(10.0))
                                    .text_color(rgb(theme.error))
                                    .child("Unreachable")
                                    .into_any_element(),
                            ),
                            RouteHealth::Unknown => None,
                        }
                    };

                    list = list.child(
                        div()
                            .py_2()
                            .when(r_idx > 0, |el| {
                                el.border_t_1().border_color(rgb(theme.border_subtle))
                            })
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
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.text))
                                                    .child(route.label.clone()),
                                            )
                                            .when_some(status_chip, |el, chip| el.child(chip)),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(11.0))
                                            .text_color(rgb(theme.text_muted))
                                            .child(route.kind.endpoint_summary()),
                                    )
                                    .when_some(r_err, |el, err| {
                                        el.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(10.5))
                                                .text_color(rgb(theme.error))
                                                .child(err),
                                        )
                                    }),
                            )
                            .when(route_len > 1, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_0p5()
                                        .when(r_idx > 0, |el2| {
                                            el2.child(
                                                icon_btn_hover(
                                                    format!("route-up-{}-{}", env.id, route.id),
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
                                                .child(icon(Icon::ArrowUp, 11.0, theme.text_muted)),
                                            )
                                        })
                                        .when(r_idx + 1 < route_len, |el2| {
                                            el2.child(
                                                icon_btn_hover(
                                                    format!("route-dn-{}-{}", env.id, route.id),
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
                                            icon_btn_hover(
                                                format!("route-del-{}-{}", env.id, route.id),
                                                22.0,
                                                theme.row_hover,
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
                                            .child(icon(Icon::X, 11.5, theme.text_muted)),
                                        ),
                                )
                            }),
                    );
                }

                Some(
                    div()
                        .pl(px(28.0))
                        .mt_2p5()
                        .pt_1()
                        .border_t_1()
                        .border_color(rgb(theme.border_subtle))
                        .flex()
                        .flex_col()
                        .child(list)
                        .child(
                            div()
                                .pt_1p5()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("env-add-route-{}", env.id)))
                                        .px_1p5()
                                        .py_1()
                                        .rounded_md()
                                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                                        .cursor_pointer()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, w, cx| {
                                                this.open_add_route_dialog(
                                                    eid_add_route.clone(),
                                                    w,
                                                    cx,
                                                );
                                            }),
                                        )
                                        .child(icon(Icon::Plus, 11.5, theme.text_muted))
                                        .child("Add route"),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "env-test-routes-{}",
                                            env.id
                                        )))
                                        .px_1p5()
                                        .py_1()
                                        .rounded_md()
                                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                                        .cursor_pointer()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.probe_env_routes(eid_probe.clone(), cx);
                                            }),
                                        )
                                        .child(if probing {
                                            icon_rotated(
                                                Icon::Loader,
                                                11.0,
                                                theme.text_muted,
                                                spin_rad,
                                            )
                                        } else {
                                            icon(Icon::RefreshCw, 11.0, theme.text_muted)
                                        })
                                        .child(if probing { "Testing…" } else { "Test" }),
                                ),
                        ),
                )
            } else {
                None
            };

            rows = rows.child(
                div()
                    .px_4()
                    .py_3()
                    .when(env_idx > 0, |el| {
                        el.border_t_1().border_color(rgb(theme.border_subtle))
                    })
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .opacity(if dimmed { 0.55 } else { 1.0 })
                                    .child(icon(
                                        if is_local {
                                            Icon::Laptop
                                        } else {
                                            Icon::Server
                                        },
                                        16.0,
                                        theme.text_muted,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .opacity(if dimmed { 0.6 } else { 1.0 })
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.text))
                                                    .child(env.name.clone()),
                                            )
                                            .when(is_workspace, |el| {
                                                el.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(rgb(theme.row_active))
                                                        .text_size(px(10.0))
                                                        .text_color(rgb(theme.text_secondary))
                                                        .child("Active"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(if status_is_error {
                                                        rgb(theme.error)
                                                    } else {
                                                        rgb(theme.text_muted)
                                                    })
                                                    .child(subtitle_left),
                                            )
                                            .when(!is_local, |el| {
                                                el.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_xs()
                                                        .text_color(rgb(theme.text_faint))
                                                        .child("·"),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "env-routes-toggle-{}",
                                                            env.id
                                                        )))
                                                        .flex_shrink_0()
                                                        .px_1()
                                                        .rounded_sm()
                                                        .cursor_pointer()
                                                        .hover(move |s| {
                                                            s.text_color(rgb(theme.text))
                                                        })
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_0p5()
                                                        .text_xs()
                                                        .text_color(if routes_open {
                                                            rgb(theme.text)
                                                        } else {
                                                            rgb(theme.text_muted)
                                                        })
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                this.toggle_env_routes_expanded(
                                                                    eid_toggle_routes.clone(),
                                                                    cx,
                                                                );
                                                            }),
                                                        )
                                                        .child(routes_toggle_label)
                                                        .child(icon(
                                                            if routes_open {
                                                                Icon::ChevronDown
                                                            } else {
                                                                Icon::ChevronRight
                                                            },
                                                            11.0,
                                                            if routes_open {
                                                                theme.text
                                                            } else {
                                                                theme.text_muted
                                                            },
                                                        )),
                                                )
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
                                    .when(!is_workspace && online, |el| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "env-use-{}",
                                                    env.id
                                                )))
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .hover(move |s| {
                                                    s.bg(rgb(theme.row_hover))
                                                        .text_color(rgb(theme.text))
                                                })
                                                .text_xs()
                                                .text_color(rgb(theme.text_muted))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.switch_active_environment(
                                                            eid_use.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child("Use"),
                                        )
                                    })
                                    .when(!is_local, |el| {
                                        el.child(
                                            pill_switch(
                                                format!("env-switch-{}", env.id),
                                                enabled,
                                                theme,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if enabled {
                                                        this.disconnect_environment(
                                                            eid_switch.clone(),
                                                            cx,
                                                        );
                                                    } else {
                                                        this.connect_environment(
                                                            eid_switch.clone(),
                                                            cx,
                                                        );
                                                    }
                                                }),
                                            ),
                                        )
                                    })
                                    .child(
                                        icon_btn_hover(
                                            format!("env-more-{}", env.id),
                                            26.0,
                                            theme.row_hover,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                                cx.stop_propagation();
                                                let x: f32 = ev.position.x.into();
                                                let y: f32 = ev.position.y.into();
                                                this.env_row_menu = Some((eid_menu.clone(), x, y));
                                                cx.notify();
                                            }),
                                        )
                                        .child(icon(Icon::MoreHorizontal, 14.0, theme.text_muted)),
                                    ),
                            ),
                    )
                    .when_some(routes_detail, |el, detail| el.child(detail)),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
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
                                    .child("Environments"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .child("Connect local and remote Dive servers."),
                            ),
                    )
                    .child(
                        div()
                            .id("env-add-header-btn")
                            .flex_shrink_0()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .hover(move |s| {
                                s.bg(rgb(theme.row_hover)).text_color(rgb(theme.text))
                            })
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.text_secondary))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, w, cx| {
                                    this.start_add_remote_env_form(w, cx);
                                }),
                            )
                            .child(icon(Icon::Plus, 12.0, theme.text_muted))
                            .child("Add environment"),
                    ),
            )
            .child(rows)
    }

    /// Floating `⋯` action menu for an environment row, rendered at the settings modal root
    /// so it is never clipped by the settings scroll area.
    pub(super) fn render_env_row_menu_overlay(
        &self,
        env_id: String,
        click_x: f32,
        click_y: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let Some(env) = self.env_store.get(&env_id).cloned() else {
            return div().into_any_element();
        };
        let is_local = env.is_local;
        let is_workspace = env.id == self.active_env_id;
        let online = self
            .env_states
            .get(&env.id)
            .is_some_and(|s| s.status.is_connected())
            || (is_workspace && self.daemon_online);
        let has_ssh_route = env
            .routes
            .iter()
            .any(|r| matches!(r.kind, RouteKind::SshTunnel { .. }));

        let menu_w = 192.0_f32;
        let left = (click_x - menu_w + 14.0).max(16.0);
        let top = (click_y + 10.0).max(16.0);

        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(rgb(if danger {
                        theme.error_surface
                    } else {
                        theme.row_hover
                    }))
                })
                .text_xs()
                .text_color(rgb(if danger { theme.error } else { theme.text }))
                .child(label)
        };

        let eid_use = env.id.clone();
        let eid_prov = env.id.clone();
        let eid_test = env.id.clone();
        let eid_route = env.id.clone();
        let eid_ssh = env.id.clone();
        let eid_pair = env.id.clone();
        let eid_edit = env.id.clone();
        let eid_del = env.id.clone();

        div()
            .id("env-row-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.env_row_menu = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("env-row-menu-popup")
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(menu_w))
                    .p_1()
                    .rounded_xl()
                    .bg(rgb(theme.surface_overlay))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_xl()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .when(!is_workspace, |el| {
                        el.child(item("env-menu-use", "Use in workspace", false).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.env_row_menu = None;
                                this.switch_active_environment(eid_use.clone(), cx);
                            }),
                        ))
                    })
                    .child(
                        item("env-menu-providers", "Manage providers", false).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.env_row_menu = None;
                                this.set_settings_open(Some(SettingsTab::Providers), cx);
                                this.select_settings_target_env(eid_prov.clone(), cx);
                            }),
                        ),
                    )
                    .child(
                        item("env-menu-test", "Test connection", false).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.env_row_menu = None;
                                this.probe_env_routes(eid_test.clone(), cx);
                            }),
                        ),
                    )
                    .when(!is_local, |el| {
                        el.child(item("env-menu-add-route", "Add route…", false).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, w, cx| {
                                this.open_add_route_dialog(eid_route.clone(), w, cx);
                            }),
                        ))
                    })
                    .when(!is_local && has_ssh_route, |el| {
                        el.child(
                            item("env-menu-ssh-setup", "Re-setup over SSH", false).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.rerun_ssh_setup_for_env(eid_ssh.clone(), true, cx);
                                }),
                            ),
                        )
                    })
                    .when(online, |el| {
                        el.child(
                            item("env-menu-copy-pair", "Copy pairing link", false).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.env_row_menu = None;
                                    this.copy_server_pairing_uri(eid_pair.clone(), cx);
                                }),
                            ),
                        )
                    })
                    .when(!is_local, |el| {
                        el.child(
                            item("env-menu-edit", "Rename / auth token…", false).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, w, cx| {
                                    this.start_edit_remote_env_form(eid_edit.clone(), w, cx);
                                }),
                            ),
                        )
                        .child(div().my_1().h(px(1.0)).bg(rgb(theme.border_subtle)))
                        .child(item("env-menu-remove", "Remove", true).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.env_row_menu = None;
                                this.delete_remote_environment(eid_del.clone(), cx);
                            }),
                        ))
                    }),
            )
            .into_any_element()
    }

    /// Clean T3-style modal dialog for:
    /// 1. Adding a new remote environment (`SSH` auto-setup | `Remote link` non-SSH)
    /// 2. Adding a route to an existing environment (`Add a route to <name>`)
    /// 3. Editing an existing environment's name / auth token
    pub(super) fn render_env_dialog_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let ssh_running = self.ssh_setup_running;
        let is_edit = self.editing_remote_env_id.is_some();
        let route_target_env = self
            .adding_route_for_env_id
            .as_deref()
            .and_then(|id| self.env_store.get(id))
            .cloned();

        let (title, subtitle): (String, String) = if is_edit {
            (
                "Edit Environment".into(),
                "Update the display name or replace the remote auth token.".into(),
            )
        } else if let Some(ref target) = route_target_env {
            (
                format!("Add a route to {}", target.name),
                "Add another address or tunnel for this server. Routes are tried from top to bottom."
                    .into(),
            )
        } else {
            (
                "Add Environment".into(),
                "Connect another Dive server to this client.".into(),
            )
        };

        let field_label = |text: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.text_secondary))
                .child(text)
        };

        let primary_btn_bg = if theme.is_dark { 0xf4f4f5 } else { 0x18181b };
        let primary_btn_hover = if theme.is_dark { 0xe4e4e7 } else { 0x27272a };
        let primary_btn_fg = if theme.is_dark { 0x09090b } else { 0xffffff };

        let body: gpui::AnyElement = if is_edit {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(field_label("Name"))
                        .child(self.env_name_input.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(field_label("Auth token (optional)"))
                        .child(self.env_token_input.clone()),
                )
                .child(
                    div()
                        .pt_1()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .id("env-dlg-edit-cancel")
                                .px_3()
                                .py_1p5()
                                .rounded_lg()
                                .border_1()
                                .border_color(rgb(theme.border))
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(theme.text_secondary))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.close_env_dialog(cx)),
                                )
                                .child("Cancel"),
                        )
                        .child(
                            div()
                                .id("env-dlg-edit-save")
                                .px_3p5()
                                .py_1p5()
                                .rounded_lg()
                                .bg(rgb(primary_btn_bg))
                                .hover(move |s| s.bg(rgb(primary_btn_hover)))
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(primary_btn_fg))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, w, cx| this.save_remote_env_form(w, cx)),
                                )
                                .child("Save"),
                        ),
                )
                .into_any_element()
        } else if route_target_env.is_some() {
            let rk = self.adding_route_kind;
            let show_extra = !matches!(rk, RouteKindChoice::Tcp);
            div()
                .flex()
                .flex_col()
                .gap_3p5()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .children(RouteKindChoice::ALL.into_iter().map(|choice| {
                            let active = rk == choice;
                            div()
                                .id(SharedString::from(format!("dlg-rk-{}", choice.label())))
                                .flex_1()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .cursor_pointer()
                                .bg(if active {
                                    rgb(theme.row_active)
                                } else {
                                    rgb(theme.surface)
                                })
                                .border_1()
                                .border_color(if active {
                                    rgb(theme.border_strong)
                                } else {
                                    rgb(theme.border)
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
                                    cx.listener(move |this, _, _, cx| {
                                        this.set_adding_route_kind(choice, cx);
                                    }),
                                )
                                .child(choice.label())
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(field_label(match rk {
                            RouteKindChoice::Tcp => "Address",
                            RouteKindChoice::SshTunnel => "SSH host",
                            RouteKindChoice::OceanP2p => "WhaleId",
                        }))
                        .child(self.env_route_addr_input.clone()),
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
                                .child(field_label("Label (optional)"))
                                .child(self.env_route_label_input.clone()),
                        )
                        .when(show_extra, |el| {
                            el.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(field_label(match rk {
                                        RouteKindChoice::SshTunnel => "Remote port",
                                        RouteKindChoice::OceanP2p => "Island URLs (optional)",
                                        RouteKindChoice::Tcp => "",
                                    }))
                                    .child(self.env_route_extra_input.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .id("env-dlg-add-route-submit")
                        .w_full()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(primary_btn_bg))
                        .hover(move |s| s.bg(rgb(primary_btn_hover)))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_1p5()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(primary_btn_fg))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, w, cx| this.add_route_to_selected_env(w, cx)),
                        )
                        .child(icon(Icon::Plus, 12.0, primary_btn_fg))
                        .child("Add route"),
                )
                .into_any_element()
        } else {
            let mode = self.connect_server_mode;
            div()
                .flex()
                .flex_col()
                .gap_4()
                // Two side-by-side mode cards matching T3 Code's `AddEnvironmentDialog`
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2p5()
                        .children(ConnectServerMode::ALL.into_iter().map(|m| {
                            let active = mode == m;
                            let card_icon = match m {
                                ConnectServerMode::SshAutoSetup => Icon::Terminal,
                                ConnectServerMode::RemoteLink => Icon::Link,
                            };
                            div()
                                .id(SharedString::from(format!("dlg-mode-{}", m.label())))
                                .flex_1()
                                .p_3()
                                .rounded_xl()
                                .cursor_pointer()
                                .bg(if active {
                                    rgb(theme.surface_raised)
                                } else {
                                    rgb(theme.surface)
                                })
                                .border_1()
                                .border_color(if active {
                                    rgb(theme.border_strong)
                                } else {
                                    rgb(theme.border)
                                })
                                .hover(move |s| {
                                    s.bg(if active {
                                        rgb(theme.surface_raised)
                                    } else {
                                        rgb(theme.row_hover)
                                    })
                                })
                                .flex()
                                .flex_col()
                                .gap_1()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, w, cx| {
                                        if !this.ssh_setup_running {
                                            this.set_connect_server_mode(m, w, cx);
                                        }
                                    }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(icon(
                                            card_icon,
                                            13.5,
                                            if active {
                                                theme.text
                                            } else {
                                                theme.text_muted
                                            },
                                        ))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.text))
                                                .child(m.label()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(rgb(theme.text_muted))
                                        .child(m.description()),
                                )
                        })),
                )
                // Mode 1: SSH (Auto-Setup)
                .when(mode == ConnectServerMode::SshAutoSetup, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(field_label("SSH host"))
                                    .child(self.ssh_target_input.clone()),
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
                                            .child(field_label("Name (optional)"))
                                            .child(self.env_name_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .w(px(104.0))
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(field_label("Port"))
                                            .child(self.ssh_port_input.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(field_label("Identity file (optional)"))
                                    .child(self.ssh_key_input.clone()),
                            )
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
                                            .child("Force update / rebuild remote binary"),
                                    ),
                            )
                            .when_some(self.ssh_setup_progress.clone(), |el2, prog| {
                                el2.child(
                                    div()
                                        .p_2p5()
                                        .rounded_lg()
                                        .bg(rgb(theme.surface))
                                        .border_1()
                                        .border_color(rgb(theme.border))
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
                                                    theme.text_muted,
                                                    spin_rad,
                                                ))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(theme.text))
                                                        .child(format!(
                                                            "Step {}/{}: {}",
                                                            prog.step,
                                                            prog.total_steps,
                                                            prog.message
                                                        )),
                                                ),
                                        )
                                        .when_some(prog.detail, |el3, det| {
                                            el3.child(
                                                div()
                                                    .pl_4()
                                                    .truncate()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(theme.text_muted))
                                                    .child(det),
                                            )
                                        }),
                                )
                            })
                            .when_some(self.ssh_setup_error.clone(), |el2, err| {
                                el2.child(
                                    div()
                                        .p_2p5()
                                        .rounded_lg()
                                        .bg(rgb(theme.error_surface))
                                        .border_1()
                                        .border_color(rgb(theme.border))
                                        .text_xs()
                                        .text_color(rgb(theme.error))
                                        .child(err),
                                )
                            })
                            .child(
                                div()
                                    .id("ssh-auto-setup-btn")
                                    .w_full()
                                    .py_2()
                                    .rounded_lg()
                                    .bg(rgb(primary_btn_bg))
                                    .hover(move |s| s.bg(rgb(primary_btn_hover)))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(primary_btn_fg))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.start_ssh_auto_setup_from_form(w, cx)
                                        }),
                                    )
                                    .child(if ssh_running {
                                        icon_rotated(Icon::Loader, 12.0, primary_btn_fg, spin_rad)
                                    } else {
                                        icon(Icon::Plus, 12.0, primary_btn_fg)
                                    })
                                    .child(if ssh_running {
                                        "Setting up…"
                                    } else {
                                        "Add environment"
                                    }),
                            ),
                    )
                })
                // Mode 2: Remote link (non-SSH, zero auto-setup)
                .when(mode == ConnectServerMode::RemoteLink, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(field_label("Server address or pairing link"))
                                    .child(self.env_pair_uri_input.clone()),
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
                                            .child(field_label("Auth token (optional for URI)"))
                                            .child(self.env_token_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .w(px(164.0))
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(field_label("Name (optional)"))
                                            .child(self.env_name_input.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .id("env-import-uri-btn")
                                    .w_full()
                                    .py_2()
                                    .rounded_lg()
                                    .bg(rgb(primary_btn_bg))
                                    .hover(move |s| s.bg(rgb(primary_btn_hover)))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(primary_btn_fg))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.import_pairing_uri_from_input(w, cx)
                                        }),
                                    )
                                    .child(icon(Icon::Plus, 12.0, primary_btn_fg))
                                    .child("Add environment"),
                            ),
                    )
                })
                .into_any_element()
        };

        div()
            .id("env-dialog-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x05060a88))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    if !this.ssh_setup_running {
                        this.close_env_dialog(cx);
                    }
                }),
            )
            .child(
                div()
                    .id("env-dialog-panel")
                    .w(px(520.0))
                    .max_w_full()
                    .rounded_2xl()
                    .bg(rgb(theme.canvas))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_2xl()
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme.text))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(theme.text_muted))
                                            .child(subtitle),
                                    ),
                            )
                            .child(
                                icon_btn_hover("env-dialog-close", 24.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            if !this.ssh_setup_running {
                                                this.close_env_dialog(cx);
                                            }
                                        }),
                                    )
                                    .child(icon(Icon::X, 13.5, theme.text_muted)),
                            ),
                    )
                    .child(body),
            )
    }
}

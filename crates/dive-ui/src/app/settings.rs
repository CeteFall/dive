use super::helpers::*;
use super::ui_kit::{icon_btn_hover, pill_switch, settings_card};
use super::*;
use crate::appearance::{FontTarget, LinkOpenTarget, ThemeMode, ThemePreset, filter_system_fonts};
use crate::icons::{Icon, icon, icon_rotated};
use crate::keybindings::{KeybindingAction, format_keystroke_display};
use dive_proto::{
    ApprovalDecision, Capability, ProviderPreset, ProviderProtocol, ReasoningEffort, RolePreset,
    SandboxMode, WhaleActivity, builtin_provider_presets, find_provider_preset,
};
use gpui::{
    ClipboardItem, Context, Div, Focusable, FontWeight, MouseButton, SharedString, Stateful, div,
    prelude::*, px, rgb, rgba,
};
use std::collections::HashSet;

fn seg_strip(theme: ThemePalette) -> Div {
    div()
        .flex_shrink_0()
        .p_0p5()
        .rounded_lg()
        .bg(rgb(theme.surface_raised))
        .border_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_row()
        .gap_0p5()
}

fn seg_btn(
    id: impl Into<SharedString>,
    label: &'static str,
    selected: bool,
    warn: bool,
    theme: ThemePalette,
) -> Stateful<Div> {
    let bg = if selected && warn {
        rgb(if theme.is_dark { 0x3a2410 } else { 0xfef3c7 })
    } else if selected {
        rgb(theme.row_active)
    } else {
        rgba(0x00000000)
    };
    let fg = if selected && warn {
        rgb(theme.warning)
    } else if selected {
        rgb(theme.text)
    } else {
        rgb(theme.text_muted)
    };
    div()
        .id(id.into())
        .px_2p5()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .bg(bg)
        .hover(move |s| s.bg(if selected { bg } else { rgb(theme.row_hover) }))
        .text_xs()
        .font_weight(if selected {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(fg)
        .child(label)
}

fn badge(label: &'static str, bg: u32, fg: u32) -> Div {
    div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .bg(rgb(bg))
        .text_size(px(10.0))
        .text_color(rgb(fg))
        .child(label)
}

fn settings_row(
    title: &'static str,
    desc: impl Into<SharedString>,
    desc_color: u32,
    border_bottom: bool,
    theme: ThemePalette,
    control: impl IntoElement,
) -> Div {
    div()
        .px_4()
        .py_3p5()
        .when(border_bottom, |el| {
            el.border_b_1().border_color(rgb(theme.border_subtle))
        })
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
                        .text_color(rgb(theme.text))
                        .child(title),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(desc_color))
                        .child(desc.into()),
                ),
        )
        .child(control)
}

impl DiveApp {
    pub(super) fn render_settings_modal(
        &self,
        active_tab: SettingsTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let tab_item =
            |tab: SettingsTab, tab_icon: Icon, label: &'static str, cx: &mut Context<Self>| {
                let sel = active_tab == tab;
                div()
                    .id(SharedString::from(format!("settings-tab-{label}")))
                    .px_2p5()
                    .py_1p5()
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
                    .gap_2()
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.set_settings_open(Some(tab), cx);
                        }),
                    )
                    .child(icon(
                        tab_icon,
                        13.5,
                        if sel { theme.text } else { theme.text_faint },
                    ))
                    .child(label)
            };
        let rail_lbl = |t: &'static str| {
            div()
                .px_2p5()
                .pt_3()
                .pb_1()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.text_faint))
                .child(t)
        };

        let body = match active_tab {
            SettingsTab::General => self.render_settings_general(cx).into_any_element(),
            SettingsTab::Appearance => self.render_settings_appearance(cx).into_any_element(),
            SettingsTab::Keybindings => self.render_shortcuts_card(cx).into_any_element(),
            SettingsTab::Environments => self.render_settings_environments(cx).into_any_element(),
            SettingsTab::Providers => self.render_settings_providers(cx).into_any_element(),
            SettingsTab::Execution => self.render_settings_execution(cx).into_any_element(),
            SettingsTab::Mesh => self.render_settings_mesh(cx).into_any_element(),
            SettingsTab::Access => self.render_settings_access(cx).into_any_element(),
        };

        let modal_p = anim_progress(self.modal_opened_at, 150.0);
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
                cx.listener(|this, _, w, cx| {
                    cx.stop_propagation();
                    this.set_settings_open(None, cx);
                    this.focus_prompt(w, cx);
                }),
            )
            .child(
                div()
                    .id("settings-modal-dialog")
                    .mt(px((1.0 - modal_p) * 10.0))
                    .w(px(940.0))
                    .max_w_full()
                    .h(px(640.0))
                    .max_h_full()
                    .rounded_2xl()
                    .overflow_hidden()
                    .bg(rgb(theme.canvas))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_2xl()
                    .flex()
                    .flex_row()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .w(px(212.0))
                            .flex_shrink_0()
                            .h_full()
                            .bg(rgb(theme.sidebar))
                            .border_r_1()
                            .border_color(rgb(theme.border_subtle))
                            .px_2p5()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(rail_lbl("Preferences"))
                            .child(tab_item(SettingsTab::General, Icon::Sliders, "General", cx))
                            .child(tab_item(
                                SettingsTab::Appearance,
                                Icon::Sparkles,
                                "Appearance",
                                cx,
                            ))
                            .child(tab_item(
                                SettingsTab::Keybindings,
                                Icon::Keyboard,
                                "Keybindings",
                                cx,
                            ))
                            .child(rail_lbl("Servers & Agent"))
                            .child(tab_item(
                                SettingsTab::Environments,
                                Icon::Server,
                                "Environments",
                                cx,
                            ))
                            .child(tab_item(
                                SettingsTab::Providers,
                                Icon::Layers,
                                "Providers",
                                cx,
                            ))
                            .child(tab_item(SettingsTab::Execution, Icon::Zap, "Execution", cx))
                            .child(rail_lbl("Ocean"))
                            .child(tab_item(SettingsTab::Mesh, Icon::Globe, "Mesh", cx))
                            .child(tab_item(SettingsTab::Access, Icon::Shield, "Access", cx)),
                    )
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .overflow_hidden()
                            .child(
                                div()
                                    .h(px(48.0))
                                    .flex_shrink_0()
                                    .w_full()
                                    .px_6()
                                    .border_b_1()
                                    .border_color(rgb(theme.border_subtle))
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
                                                    .text_color(rgb(theme.text_muted))
                                                    .child("Settings"),
                                            )
                                            .child(
                                                div().text_color(rgb(theme.text_faint)).child("/"),
                                            )
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.text))
                                                    .child(active_tab.title()),
                                            ),
                                    )
                                    .child(
                                        icon_btn_hover("close-settings-x", 26.0, theme.row_hover)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, w, cx| {
                                                    this.set_settings_open(None, cx);
                                                    this.focus_prompt(w, cx);
                                                }),
                                            )
                                            .child(icon(Icon::X, 14.0, theme.text_muted)),
                                    ),
                            )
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
                                            .when(active_tab.is_server_scoped(), |el| {
                                                el.child(self.render_settings_target_server_bar(cx))
                                            })
                                            .child(body),
                                    ),
                            )
                            .when_some(self.toast.clone(), |el, (msg, is_err)| {
                                el.child(
                                    div()
                                        .absolute()
                                        .top(px(54.0))
                                        .right(px(24.0))
                                        .max_w(px(340.0))
                                        .px_3()
                                        .py_1p5()
                                        .rounded_lg()
                                        .bg(rgb(theme.surface_overlay))
                                        .border_1()
                                        .border_color(rgb(theme.border_strong))
                                        .shadow_lg()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div().flex_shrink_0().size(px(6.0)).rounded_full().bg(
                                                rgb(if is_err {
                                                    theme.error
                                                } else {
                                                    theme.text_muted
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(if is_err {
                                                    rgb(theme.error)
                                                } else {
                                                    rgb(theme.text_secondary)
                                                })
                                                .child(msg),
                                        ),
                                )
                            }),
                    ),
            )
            .when(self.env_dialog_open, |el| {
                el.child(self.render_env_dialog_overlay(cx))
            })
            .when_some(self.env_row_menu.clone(), |el, (env_id, x, y)| {
                el.child(self.render_env_row_menu_overlay(env_id, x, y, cx))
            })
    }

    fn render_settings_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let group = |title: &'static str, card: Div| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.text))
                        .child(title),
                )
                .child(
                    card.rounded_xl()
                        .bg(rgb(theme.surface))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .flex_col(),
                )
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(group(
                "Messages",
                div()
                    .child(settings_row(
                        "Message style",
                        "Subtle uses compact inline rows; Standard shows full chat cards.",
                        theme.text_muted,
                        true,
                        theme,
                        seg_strip(theme)
                            .child(
                                seg_btn("mode-Subtle", "Subtle", self.message_style == MessageStyle::Subtle, false, theme)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.message_style = MessageStyle::Subtle;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                seg_btn("mode-Standard", "Standard", self.message_style == MessageStyle::Standard, false, theme)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.message_style = MessageStyle::Standard;
                                        cx.notify();
                                    })),
                            ),
                    ))
                    .child(settings_row(
                        "Expand reasoning by default",
                        "Automatically expand DeepSeek reasoning blocks in threads.",
                        theme.text_muted,
                        false,
                        theme,
                        pill_switch("toggle-default-reasoning", self.expand_reasoning_by_default, theme).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.expand_reasoning_by_default = !this.expand_reasoning_by_default;
                                this.expanded_items.clear();
                                cx.notify();
                            }),
                        ),
                    )),
            ))
            .child({
                let link_target = self.appearance.link_open_target();
                let cmd_inverts = self.appearance.cmd_click_inverts_link_target();
                let target_desc = match (link_target, cmd_inverts) {
                    (LinkOpenTarget::SidePanel, true) => {
                        "Open web links in Dive's built-in side panel browser. Hold ⌘ and click to open in your default browser."
                    }
                    (LinkOpenTarget::SidePanel, false) => {
                        "Always open web links inside Dive's built-in side panel browser."
                    }
                    (LinkOpenTarget::DefaultBrowser, true) => {
                        "Open web links in your system default browser. Hold ⌘ and click to open in Dive's side panel."
                    }
                    (LinkOpenTarget::DefaultBrowser, false) => {
                        "Always open web links in your system default browser."
                    }
                };
                group(
                    "Links & Browser",
                    div()
                        .child(settings_row(
                            "Open links in",
                            target_desc,
                            theme.text_muted,
                            true,
                            theme,
                            seg_strip(theme)
                                .child(
                                    seg_btn(
                                        "link-target-side-panel",
                                        "Side Panel",
                                        link_target == LinkOpenTarget::SidePanel,
                                        false,
                                        theme,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.appearance
                                                .set_link_open_target(LinkOpenTarget::SidePanel);
                                            cx.notify();
                                        }),
                                    ),
                                )
                                .child(
                                    seg_btn(
                                        "link-target-default-browser",
                                        "Default Browser",
                                        link_target == LinkOpenTarget::DefaultBrowser,
                                        false,
                                        theme,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.appearance.set_link_open_target(
                                                LinkOpenTarget::DefaultBrowser,
                                            );
                                            cx.notify();
                                        }),
                                    ),
                                ),
                        ))
                        .child(settings_row(
                            "⌘+Click switches target",
                            "Hold ⌘ (or Ctrl) while clicking a link to invert between Side Panel and Default Browser.",
                            theme.text_muted,
                            false,
                            theme,
                            pill_switch("toggle-cmd-click-inverts", cmd_inverts, theme)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        let next = !this.appearance.cmd_click_inverts_link_target();
                                        this.appearance.set_cmd_click_inverts_link_target(next);
                                        cx.notify();
                                    }),
                                ),
                        )),
                )
            })
            .child(group(
                "Sidebar",
                div()
                    .child(settings_row(
                        "Sidebar view",
                        "Settled shows flat Active cards with collapsible Working & Settled shelves; Projects groups by folder.",
                        theme.text_muted,
                        true,
                        theme,
                        seg_strip(theme)
                            .child(
                                seg_btn("sidebar-view-Settled", "Settled", self.sidebar_view_mode == SidebarViewMode::Settled, false, theme)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.sidebar_view_mode = SidebarViewMode::Settled;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                seg_btn("sidebar-view-Projects", "Projects", self.sidebar_view_mode == SidebarViewMode::Projects, false, theme)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.sidebar_view_mode = SidebarViewMode::Projects;
                                        cx.notify();
                                    })),
                            ),
                    ))
                    .child(settings_row(
                        "Show sidebar",
                        "Toggle session navigation rail on the left (⌘B).",
                        theme.text_muted,
                        false,
                        theme,
                        pill_switch("toggle-sidebar-setting", self.sidebar_open, theme).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.set_sidebar_open(!this.sidebar_open, cx)),
                        ),
                    )),
            ))
    }

    fn render_settings_appearance(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let cfg = &self.appearance.config;
        let cur_mode = cfg.mode;
        let cur_preset = cfg.theme;

        let mut theme_grid = div().flex().flex_row().flex_wrap().gap_2();
        for preset in ThemePreset::ALL {
            let pal = preset.palette(cur_mode);
            let sel = preset == cur_preset;
            let swatches = pal.swatches();
            theme_grid = theme_grid.child(
                div()
                    .id(SharedString::from(format!("theme-preset-{}", preset.id())))
                    .w(px(154.0))
                    .p_2p5()
                    .rounded_xl()
                    .cursor_pointer()
                    .bg(if sel {
                        rgb(theme.row_active)
                    } else {
                        rgb(theme.surface_raised)
                    })
                    .border_1()
                    .border_color(if sel {
                        rgb(theme.accent)
                    } else {
                        rgb(theme.border)
                    })
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.set_theme_preset(preset, cx);
                        }),
                    )
                    .child(
                        div()
                            .h(px(28.0))
                            .w_full()
                            .rounded_lg()
                            .bg(rgb(pal.canvas))
                            .border_1()
                            .border_color(rgb(pal.border))
                            .px_2()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().flex().flex_row().items_center().gap_1().children(
                                swatches.into_iter().map(|c| {
                                    div()
                                        .size(px(11.0))
                                        .rounded_full()
                                        .bg(rgb(c))
                                        .border_1()
                                        .border_color(rgb(pal.border_strong))
                                }),
                            ))
                            .when(sel, |el| el.child(icon(Icon::Check, 12.0, pal.accent))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(if sel {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(rgb(theme.text))
                            .child(preset.label()),
                    ),
            );
        }

        let render_font_row = |target: FontTarget,
                               title: &'static str,
                               desc: &'static str,
                               border_top: bool,
                               preview: Option<Div>,
                               cx: &mut Context<Self>| {
            let id_prefix = target.id();
            let input = self.font_input(target).clone();
            let query = input.read(cx).text().to_string();
            let committed = self.appearance.font_value(target).to_string();
            let size_val = self.appearance.font_size(target);
            let is_open = self.open_font_picker == Some(target);
            let customized = self.appearance.is_font_customized(target);

            let combobox = div()
                .w(px(220.0))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                if this.open_font_picker != Some(target) {
                                    this.open_font_picker = Some(target);
                                    cx.notify();
                                }
                            }),
                        )
                        .child(input.clone()),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("font-toggle-{id_prefix}")))
                        .size(px(28.0))
                        .flex_shrink_0()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if is_open {
                            rgb(theme.row_active)
                        } else {
                            rgb(theme.surface_raised)
                        })
                        .border_1()
                        .border_color(if is_open {
                            rgb(theme.accent)
                        } else {
                            rgb(theme.border)
                        })
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, w, cx| {
                                if this.open_font_picker == Some(target) {
                                    this.close_font_picker_and_revert(w, cx);
                                } else {
                                    this.open_font_picker = Some(target);
                                    let fh = this.font_input(target).focus_handle(cx);
                                    w.focus(&fh, cx);
                                    cx.notify();
                                }
                            }),
                        )
                        .child(icon(Icon::ChevronDown, 12.5, theme.text_muted)),
                );

            let stepper = div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_0p5()
                .p_0p5()
                .rounded_lg()
                .bg(rgb(theme.surface_raised))
                .border_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .id(SharedString::from(format!("size-{id_prefix}-dec")))
                        .size(px(22.0))
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(rgb(theme.text_secondary))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.adjust_font_size(target, -1, cx)
                            }),
                        )
                        .child("−"),
                )
                .child(
                    div()
                        .min_w(px(38.0))
                        .flex()
                        .justify_center()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.text))
                        .child(format!("{size_val} px")),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("size-{id_prefix}-inc")))
                        .size(px(22.0))
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(rgb(theme.text_secondary))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| this.adjust_font_size(target, 1, cx)),
                        )
                        .child("+"),
                );

            let dropdown = is_open.then(|| {
                let q = query.trim();
                let q_lower = q.to_ascii_lowercase();
                let matches = filter_system_fonts(&self.system_fonts, q);
                let total_matches = matches.len();
                let exact_match = matches.iter().any(|f| f.eq_ignore_ascii_case(q));
                let show_default = q.is_empty()
                    || "default".contains(&q_lower)
                    || target.default_label().to_ascii_lowercase().contains(&q_lower);

                let mut list = div()
                    .id(SharedString::from(format!("font-list-{id_prefix}")))
                    .max_h(px(216.0))
                    .overflow_y_scroll()
                    .p_1()
                    .flex()
                    .flex_col()
                    .gap_0p5();

                if !q.is_empty() && !exact_match {
                    let custom_val = q.to_string();
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("font-custom-{id_prefix}")))
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(rgb(theme.accent_surface))
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| {
                                this.apply_font_choice(target, custom_val.clone(), w, cx);
                            }))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text))
                                    .child(format!("Use \"{q}\"")),
                            )
                            .child(div().flex_shrink_0().text_size(px(10.0)).text_color(rgb(theme.accent)).child("Enter ↵")),
                    );
                }

                if show_default {
                    let sel = committed.is_empty();
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("font-opt-{id_prefix}-default")))
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if sel { rgb(theme.row_active) } else { rgba(0x00000000) })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| {
                                this.apply_font_choice(target, String::new(), w, cx);
                            }))
                            .child(div().text_xs().text_color(rgb(theme.text)).child(target.default_label()))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().text_size(px(10.0)).text_color(rgb(theme.text_faint)).child("default"))
                                    .when(sel, |el| el.child(icon(Icon::Check, 12.0, theme.accent))),
                            ),
                    );
                }

                for (idx, font) in matches.into_iter().take(120).enumerate() {
                    let sel = committed.eq_ignore_ascii_case(font);
                    let chosen = font.to_string();
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("font-opt-{id_prefix}-{idx}")))
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if sel { rgb(theme.row_active) } else { rgba(0x00000000) })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| {
                                this.apply_font_choice(target, chosen.clone(), w, cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(SharedString::from(font.to_string()))
                                    .text_xs()
                                    .text_color(rgb(theme.text))
                                    .child(font.to_string()),
                            )
                            .when(sel, |el| el.child(icon(Icon::Check, 12.0, theme.accent))),
                    );
                }

                if total_matches == 0 && !show_default && q.is_empty() {
                    list = list.child(div().px_2p5().py_2().text_xs().text_color(rgb(theme.text_muted)).child("No installed fonts found."));
                } else if total_matches > 120 {
                    list = list.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .text_size(px(10.0))
                            .text_color(rgb(theme.text_faint))
                            .child(format!("Showing 120 of {total_matches} installed fonts — type above to filter")),
                    );
                }

                div()
                    .w_full()
                    .rounded_lg()
                    .bg(rgb(theme.surface_overlay))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_md()
                    .child(list)
            });

            div()
                .py_3()
                .when(border_top, |el| {
                    el.border_t_1().border_color(rgb(theme.border_subtle))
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
                                        .text_color(rgb(theme.text))
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .child(desc),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .when(customized, |el| {
                                    el.child(
                                        icon_btn_hover(
                                            format!("font-reset-{id_prefix}"),
                                            24.0,
                                            theme.row_hover,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, w, cx| {
                                                this.reset_font(target, w, cx)
                                            }),
                                        )
                                        .child(icon(
                                            Icon::RotateCcw,
                                            11.5,
                                            theme.text_muted,
                                        )),
                                    )
                                })
                                .child(combobox)
                                .child(stepper),
                        ),
                )
                .when_some(dropdown, |el, dd| el.child(dd))
                .when_some(preview, |el, pv| el.child(pv))
        };

        let code_preview = div()
            .px_3()
            .py_1p5()
            .rounded_md()
            .bg(rgb(theme.code_bg))
            .border_1()
            .border_color(rgb(theme.border_subtle))
            .font_family(SharedString::from(self.appearance.code_font().to_string()))
            .text_size(px(cfg.code_font_size as f32))
            .text_color(rgb(theme.code_fg))
            .child("fn dive(ocean: &Ocean) -> Result<()> { Ok(()) }");

        let terminal_preview = div()
            .px_3()
            .py_1p5()
            .rounded_md()
            .bg(rgb(theme.terminal_bg))
            .border_1()
            .border_color(rgb(theme.border_subtle))
            .font_family(SharedString::from(
                self.appearance.terminal_font().to_string(),
            ))
            .text_size(px(cfg.terminal_font_size as f32))
            .text_color(rgb(theme.terminal_fg))
            .child("$ cargo test --workspace  # ok. 32 passed");

        let ui_row = render_font_row(
            FontTarget::Ui,
            "Interface",
            "Everything outside code blocks and the terminal.",
            true,
            None,
            cx,
        );
        let code_row = render_font_row(
            FontTarget::Code,
            "Code",
            "Code blocks, inline code, and Git diffs.",
            true,
            Some(code_preview),
            cx,
        );
        let term_row = render_font_row(
            FontTarget::Terminal,
            "Terminal",
            "Integrated PTY terminal shell.",
            true,
            Some(terminal_preview),
            cx,
        );

        let any_font_custom = self.appearance.is_font_customized(FontTarget::Ui)
            || self.appearance.is_font_customized(FontTarget::Code)
            || self.appearance.is_font_customized(FontTarget::Terminal);

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                settings_card(theme)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child("Theme"))
                                    .child(div().text_xs().text_color(rgb(theme.text_muted)).child("Choose a color mode and built-in theme dialect.")),
                            )
                            .child(
                                seg_strip(theme)
                                    .child(
                                        seg_btn("theme-mode-dark", "Dark", cur_mode == ThemeMode::Dark, false, theme)
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.set_theme_mode(ThemeMode::Dark, cx))),
                                    )
                                    .child(
                                        seg_btn("theme-mode-light", "Light", cur_mode == ThemeMode::Light, false, theme)
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.set_theme_mode(ThemeMode::Light, cx))),
                                    ),
                            ),
                    )
                    .child(theme_grid),
            )
            .child(
                settings_card(theme)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child("Typography"))
                                    .child(div().text_xs().text_color(rgb(theme.text_muted)).child("Pick from installed system fonts or enter any font family name and press Enter.")),
                            )
                            .when(any_font_custom, |el| {
                                el.child(
                                    div()
                                        .id("typography-reset-btn")
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(rgb(theme.surface_raised))
                                        .border_1()
                                        .border_color(rgb(theme.border))
                                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                                        .text_xs()
                                        .text_color(rgb(theme.text_secondary))
                                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.reset_typography(w, cx)))
                                        .child("Reset all"),
                                )
                            }),
                    )
                    .child(ui_row)
                    .child(code_row)
                    .child(term_row),
            )
    }

    fn render_shortcuts_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let mut custom_rows = div().flex().flex_col().gap_1p5();
        for action in KeybindingAction::ALL {
            let is_rec = self.recording_keybinding == Some(action);
            let is_custom = self.keybindings.is_customized(action);
            let display = format_keystroke_display(self.keybindings.binding(action));
            custom_rows = custom_rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(rgb(theme.border_subtle))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text))
                                    .child(action.label()),
                            )
                            .when(is_custom, |el| {
                                el.child(badge("Custom", theme.accent_surface, theme.accent))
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
                                    icon_btn_hover(
                                        format!("kb-reset-{}", action.id()),
                                        22.0,
                                        theme.row_hover,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.reset_keybinding(action, cx)
                                        }),
                                    )
                                    .child(icon(
                                        Icon::RotateCcw,
                                        11.5,
                                        theme.text_muted,
                                    )),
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
                                        rgb(theme.accent_surface)
                                    } else {
                                        rgb(theme.surface_raised)
                                    })
                                    .border_1()
                                    .border_color(if is_rec {
                                        rgb(theme.accent)
                                    } else {
                                        rgb(theme.border)
                                    })
                                    .hover(move |s| {
                                        s.bg(if is_rec {
                                            rgb(theme.accent_surface)
                                        } else {
                                            rgb(theme.row_hover)
                                        })
                                    })
                                    .text_size(px(11.0))
                                    .text_color(if is_rec {
                                        rgb(theme.accent)
                                    } else {
                                        rgb(theme.text_secondary)
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, w, cx| {
                                            if this.recording_keybinding == Some(action) {
                                                this.recording_keybinding = None;
                                            } else {
                                                this.recording_keybinding = Some(action);
                                                w.focus(&this.focus_handle, cx);
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    .child(if is_rec {
                                        "Press shortcut... (Esc to cancel)".into()
                                    } else {
                                        display
                                    }),
                            ),
                    ),
            );
        }

        let builtins = [
            ("Back to workspace / dismiss", "Esc"),
            ("Send message / run command", "Enter / ⌘ Enter"),
            (
                "Switch session or settings tab 1–4",
                "⌘ 1 · ⌘ 2 · ⌘ 3 · ⌘ 4",
            ),
            ("Word / line edit in input", "⌥ ⌫ · ⌘ ⌫ · ⌥ ←/→ · ⌘ ←/→"),
            ("Undo / Redo in input", "⌘ Z  /  ⌘ ⇧ Z"),
        ];
        let mut builtin_list = div().flex().flex_col().gap_1();
        for (action, keys) in builtins {
            builtin_list = builtin_list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .py_1()
                    .border_b_1()
                    .border_color(rgb(theme.border_subtle))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child(action),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(rgb(theme.surface_raised))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_muted))
                            .child(keys),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_4()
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
                                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child("Custom Shortcuts"))
                                    .child(div().text_xs().text_color(rgb(theme.text_muted)).child("Click any keycap to record a new shortcut (requires ⌘, ⌃, ⌥, or F-key).")),
                            )
                            .when(self.keybindings.has_any_custom(), |el| {
                                el.child(
                                    div()
                                        .id("kb-reset-all")
                                        .flex_shrink_0()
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
                                        .text_xs()
                                        .text_color(rgb(theme.text_secondary))
                                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.reset_all_keybindings(cx)))
                                        .child(icon(Icon::RotateCcw, 11.5, theme.text_muted))
                                        .child("Reset all"),
                                )
                            }),
                    )
                    .child(custom_rows),
            )
            .child(
                settings_card(theme)
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child("Built-in Editing & Navigation"))
                    .child(builtin_list),
            )
    }

    fn render_settings_execution(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let target_id = self.settings_target_env_id.clone();
        let target_is_local = target_id == LOCAL_ENVIRONMENT_ID;
        let target_name = self.env_display_name(&target_id);
        let target_rt = self.settings_target_runtime();
        let current_effort = target_rt.reasoning_effort;
        let current_sandbox = target_rt.sandbox_mode;

        let mut project_rows = div().flex().flex_col().gap_1p5();
        if target_rt.projects.is_empty() {
            project_rows = project_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(format!("No projects registered on {target_name}.")),
            );
        } else {
            for proj in &target_rt.projects {
                let is_active = target_rt.active_project_id.as_deref() == Some(proj.id.as_str());
                let pid_del = proj.id.clone();
                let eid_del = target_id.clone();
                project_rows = project_rows.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(theme.surface_raised))
                        .border_1()
                        .border_color(if is_active {
                            rgb(theme.accent)
                        } else {
                            rgb(theme.border)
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
                                        .child(icon(Icon::Folder, 12.0, theme.accent))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.text))
                                                .child(proj.name.clone()),
                                        )
                                        .when(is_active, |el| {
                                            el.child(badge(
                                                "Active",
                                                theme.accent_surface,
                                                theme.accent,
                                            ))
                                        }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.text_muted))
                                        .child(proj.path.clone()),
                                ),
                        )
                        .child(
                            icon_btn_hover(
                                format!("exec-del-proj-{}", proj.id),
                                22.0,
                                theme.error_surface,
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.remove_project_for_env(
                                        eid_del.clone(),
                                        pid_del.clone(),
                                        cx,
                                    );
                                }),
                            )
                            .child(icon(Icon::Trash, 11.5, theme.error)),
                        ),
                );
            }
        }
        let add_proj_env_id = target_id.clone();

        div()
            .flex()
            .flex_col()
            .gap_5()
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
                            .child(format!("Reasoning & Sandbox · {target_name}")),
                    )
                    .child(
                        div()
                            .rounded_xl()
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .flex()
                            .flex_col()
                            .child(settings_row(
                                "Reasoning effort",
                                "Controls thinking depth sent to reasoning-capable models.",
                                theme.text_muted,
                                true,
                                theme,
                                seg_strip(theme).children(ReasoningEffort::ALL.into_iter().map(
                                    |e| {
                                        seg_btn(
                                            format!("set-effort-{}", e.label()),
                                            e.label(),
                                            current_effort == e,
                                            false,
                                            theme,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.set_reasoning_effort_for_settings(e, cx)
                                            }),
                                        )
                                    },
                                )),
                            ))
                            .child(settings_row(
                                "Sandbox mode",
                                current_sandbox.description(),
                                if current_sandbox == SandboxMode::FullAccess {
                                    theme.warning
                                } else {
                                    theme.text_muted
                                },
                                false,
                                theme,
                                seg_strip(theme).children(SandboxMode::ALL.into_iter().map(|m| {
                                    seg_btn(
                                        format!("set-sandbox-{}", m.label()),
                                        m.label(),
                                        current_sandbox == m,
                                        m == SandboxMode::FullAccess,
                                        theme,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.set_sandbox_mode_for_settings(m, cx)
                                        }),
                                    )
                                })),
                            )),
                    ),
            )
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
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.text))
                                    .child(format!(
                                        "Projects on {target_name} ({})",
                                        target_rt.projects.len()
                                    )),
                            )
                            .child(
                                div()
                                    .id("exec-add-project-btn")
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
                                    .text_xs()
                                    .text_color(rgb(theme.text_secondary))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            if target_is_local {
                                                this.open_add_project_picker(cx);
                                            } else {
                                                this.open_remote_project_modal(
                                                    add_proj_env_id.clone(),
                                                    cx,
                                                );
                                            }
                                        }),
                                    )
                                    .child(icon(Icon::FolderPlus, 12.0, theme.text_secondary))
                                    .child(if target_is_local {
                                        "Add Folder…"
                                    } else {
                                        "Add Remote Path…"
                                    }),
                            ),
                    )
                    .child(project_rows),
            )
    }

    fn render_settings_providers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let target_name = self.env_display_name(&self.settings_target_env_id);
        let target_rt = self.settings_target_runtime();
        let active_pid = target_rt.active_provider_id.clone();
        let active_model = target_rt.active_model.clone();
        let can_delete = target_rt.providers.len() > 1;
        let connected_count = self.connected_env_ids().len();

        let mut provider_cards = div().flex().flex_col().gap_2();
        for p in &target_rt.providers {
            let is_active = p.id == active_pid;
            let is_editing = self.editing_provider_id.as_deref() == Some(p.id.as_str());
            let is_local = provider_is_local_no_key(p);
            let (pid_use, pid_del, p_edit) = (p.id.clone(), p.id.clone(), p.clone());

            let mut model_chips = div().flex().flex_row().flex_wrap().gap_1p5();
            for m in &p.models {
                let sel = is_active && *m == active_model;
                let (pid_c, m_c) = (p.id.clone(), m.clone());
                model_chips = model_chips.child(
                    div()
                        .id(SharedString::from(format!("pm-{}-{}", p.id, m)))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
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
                        .text_size(px(11.0))
                        .text_color(if sel {
                            rgb(theme.accent)
                        } else {
                            rgb(theme.text_secondary)
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.select_provider_for_settings(
                                    pid_c.clone(),
                                    Some(m_c.clone()),
                                    cx,
                                );
                            }),
                        )
                        .child(m.clone()),
                );
            }

            let (key_lbl, key_col) = if p.protocol.is_acp() {
                ("ACP stdio", theme.accent)
            } else if p.has_api_key {
                ("Key saved", theme.success)
            } else if is_local {
                ("Local", theme.accent)
            } else {
                ("No key", theme.text_muted)
            };

            provider_cards =
                provider_cards.child(
                    div()
                        .p_3()
                        .rounded_lg()
                        .bg(if is_active {
                            rgb(theme.surface_raised)
                        } else {
                            rgb(theme.surface)
                        })
                        .border_1()
                        .border_color(if is_editing {
                            rgb(theme.accent)
                        } else if is_active {
                            rgb(theme.border_strong)
                        } else {
                            rgb(theme.border)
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
                                                .text_color(rgb(theme.text))
                                                .child(p.name.clone()),
                                        )
                                        .when(is_active, |el| {
                                            el.child(badge(
                                                "Active",
                                                theme.accent_surface,
                                                theme.accent,
                                            ))
                                        })
                                        .when(p.protocol == ProviderProtocol::OpenAiResponses, |el| {
                                            el.child(badge(
                                                "Responses API",
                                                theme.accent_surface,
                                                theme.accent,
                                            ))
                                        })
                                        .when(p.protocol == ProviderProtocol::Anthropic, |el| {
                                            el.child(badge(
                                                "Anthropic API",
                                                theme.accent_surface,
                                                theme.accent,
                                            ))
                                        })
                                        .when(p.protocol == ProviderProtocol::Acp, |el| {
                                            el.child(badge(
                                                "ACP",
                                                theme.accent_surface,
                                                theme.accent,
                                            ))
                                        })
                                        .when(p.preset_id.is_none(), |el| {
                                            el.child(badge(
                                                "Custom",
                                                theme.row_active,
                                                theme.text_muted,
                                            ))
                                        })
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(rgb(key_col))
                                                .child(key_lbl),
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
                                                        p.id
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
                                                            this.select_provider_for_settings(
                                                                pid_use.clone(),
                                                                None,
                                                                cx,
                                                            )
                                                        }),
                                                    )
                                                    .child("Use"),
                                            )
                                        })
                                        .child(
                                            icon_btn_hover(
                                                format!("edit-prov-{}", p.id),
                                                24.0,
                                                theme.row_hover,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, w, cx| {
                                                    this.load_provider_into_form(&p_edit, w, cx)
                                                }),
                                            )
                                            .child(icon(Icon::Pencil, 12.5, theme.text_muted)),
                                        )
                                        .when(can_delete, |el| {
                                            el.child(
                                                icon_btn_hover(
                                                    format!("del-prov-{}", p.id),
                                                    24.0,
                                                    theme.error_surface,
                                                )
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.delete_provider(pid_del.clone(), cx)
                                                    }),
                                                )
                                                .child(icon(Icon::Trash, 12.5, theme.error)),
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
                                .text_color(rgb(theme.text_muted))
                                .child(if p.protocol.is_acp() {
                                    let cmd = p.acp_command.as_deref().unwrap_or("(unset)");
                                    if p.acp_args.is_empty() {
                                        format!("$ {cmd}")
                                    } else {
                                        format!("$ {cmd} {}", p.acp_args.join(" "))
                                    }
                                } else {
                                    p.base_url.clone()
                                }),
                        )
                        .child(model_chips),
                );
        }

        let current_filter = self.provider_preset_filter;
        let is_adding_custom =
            self.editing_provider_id.is_none() && self.editing_provider_preset_id.is_none();
        let mut tiles: Vec<Option<ProviderPreset>> = builtin_provider_presets()
            .into_iter()
            .filter(|p| current_filter.matches(p.category))
            .map(Some)
            .collect();
        tiles.push(None);

        let mut preset_grid = div().flex().flex_col().gap_2();
        for pair in tiles.chunks(2) {
            let mut row = div().flex().flex_row().gap_2().w_full();
            for tile in pair {
                match tile {
                    Some(preset) => {
                        let added = target_rt.providers.iter().any(|p| {
                            p.preset_id.as_deref() == Some(preset.id.as_str()) || p.id == preset.id
                        });
                        let sel = self.editing_provider_id.is_none()
                            && self.editing_provider_preset_id.as_deref()
                                == Some(preset.id.as_str());
                        let click = preset.clone();
                        row = row.child(
                            div()
                                .id(SharedString::from(format!("preset-tile-{}", preset.id)))
                                .flex_1()
                                .min_w_0()
                                .px_3()
                                .py_2p5()
                                .rounded_lg()
                                .cursor_pointer()
                                .bg(if sel {
                                    rgb(theme.accent_surface)
                                } else {
                                    rgb(theme.surface)
                                })
                                .border_1()
                                .border_color(if sel {
                                    rgb(theme.accent)
                                } else if added {
                                    rgb(theme.border_strong)
                                } else {
                                    rgb(theme.border)
                                })
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, w, cx| {
                                        this.select_provider_preset(&click, w, cx)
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
                                                        .text_color(rgb(theme.text))
                                                        .child(preset.name.clone()),
                                                )
                                                .when(
                                                    preset.protocol == ProviderProtocol::Anthropic,
                                                    |el| {
                                                        el.child(badge(
                                                            "Anthropic",
                                                            theme.accent_surface,
                                                            theme.accent,
                                                        ))
                                                    },
                                                )
                                                .when(
                                                    preset.protocol == ProviderProtocol::Acp,
                                                    |el| {
                                                        el.child(badge(
                                                            "ACP",
                                                            theme.accent_surface,
                                                            theme.accent,
                                                        ))
                                                    },
                                                ),
                                        )
                                        .child(if added {
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_0p5()
                                                .text_size(px(10.0))
                                                .text_color(rgb(theme.success))
                                                .child(icon(Icon::Check, 11.0, theme.success))
                                                .child("Added")
                                                .into_any_element()
                                        } else {
                                            icon(Icon::Plus, 12.0, theme.text_muted)
                                                .into_any_element()
                                        }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.text_muted))
                                        .child(preset.description.clone()),
                                ),
                        );
                    }
                    None => {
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
                                    rgb(theme.accent_surface)
                                } else {
                                    rgb(theme.surface)
                                })
                                .border_1()
                                .border_color(if is_adding_custom {
                                    rgb(theme.accent)
                                } else {
                                    rgb(theme.border_strong)
                                })
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, w, cx| {
                                        this.start_custom_provider_form(w, cx)
                                    }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(icon(Icon::Plus, 12.5, theme.accent))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.accent))
                                                .child("Custom Provider"),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.text_muted))
                                        .child("Any OpenAI, Anthropic, or ACP harness"),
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

        let form_heading = match (&self.editing_provider_id, &self.editing_provider_preset_id) {
            (Some(id), _) => format!("Edit Provider ({id}) · {target_name}"),
            (None, Some(pid)) => format!(
                "Add {} · {target_name}",
                find_provider_preset(pid).map_or_else(|| pid.clone(), |p| p.name)
            ),
            (None, None) => format!("Add Custom Provider · {target_name}"),
        };
        let current_models: HashSet<String> = self
            .model_input
            .read(cx)
            .text()
            .split([',', '\n'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let fetching = self.fetching_provider_models;
        let mut discovered_chips = div().flex().flex_row().flex_wrap().gap_1p5();
        for m in self.discovered_models.iter().take(24) {
            let in_input = current_models.contains(m);
            let m_c = m.clone();
            discovered_chips = discovered_chips.child(
                div()
                    .id(SharedString::from(format!("disc-model-{m}")))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if in_input {
                        rgb(theme.accent_surface)
                    } else {
                        rgb(theme.surface_raised)
                    })
                    .border_1()
                    .border_color(if in_input {
                        rgb(theme.accent)
                    } else {
                        rgb(theme.border)
                    })
                    .hover(move |s| {
                        s.bg(if in_input {
                            rgb(theme.accent_surface)
                        } else {
                            rgb(theme.row_hover)
                        })
                    })
                    .text_size(px(10.5))
                    .text_color(if in_input {
                        rgb(theme.accent)
                    } else {
                        rgb(theme.text_muted)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, w, cx| {
                            this.toggle_discovered_model_in_form(m_c.clone(), w, cx)
                        }),
                    )
                    .child(format!("{} {m}", if in_input { "✓" } else { "+" })),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_5()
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
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child(format!("Configured Providers on {target_name} ({})", target_rt.providers.len())))
                            .child(
                                div()
                                    .id("new-provider-btn")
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
                                    .text_xs()
                                    .text_color(rgb(theme.text_secondary))
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.start_custom_provider_form(w, cx)))
                                    .child(icon(Icon::Plus, 12.5, theme.text_secondary))
                                    .child("Custom Provider"),
                            ),
                    )
                    .child(provider_cards),
            )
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
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child("Add Provider"))
                            .child(seg_strip(theme).children(ProviderPresetFilter::ALL.into_iter().map(|f| {
                                seg_btn(format!("preset-filter-{}", f.label()), f.label(), current_filter == f, false, theme)
                                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                        this.provider_preset_filter = f;
                                        cx.notify();
                                    }))
                            }))),
                    )
                    .child(preset_grid),
            )
            .child(
                settings_card(theme)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child(form_heading))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .when(connected_count > 1, |el| {
                                        el.child(
                                            div()
                                                .id("models-push-all-btn")
                                                .flex_shrink_0()
                                                .px_3()
                                                .py_1p5()
                                                .rounded_lg()
                                                .bg(rgb(theme.surface_raised))
                                                .border_1()
                                                .border_color(rgb(theme.border))
                                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                .cursor_pointer()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.text_secondary))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, w, cx| {
                                                        this.push_provider_form_to_all_connected(
                                                            w, cx,
                                                        )
                                                    }),
                                                )
                                                .child(format!(
                                                    "Push to All Connected ({connected_count})"
                                                )),
                                        )
                                    })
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
                                                cx.listener(|this, _, w, cx| {
                                                    this.save_provider_form(w, cx)
                                                }),
                                            )
                                            .child("Save & Activate"),
                                    ),
                            ),
                    )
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
                                    .child(div().text_xs().text_color(rgb(theme.text_muted)).child("API Protocol"))
                                    .child(seg_strip(theme).children(ProviderProtocol::ALL.into_iter().map(|proto| {
                                        seg_btn(format!("set-proto-{}", proto.short_label()), proto.label(), self.editing_provider_protocol == proto, false, theme)
                                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_editing_provider_protocol(proto, cx)))
                                    }))),
                            )
                            .child(div().text_size(px(10.5)).text_color(rgb(theme.text_muted)).child(self.editing_provider_protocol.description())),
                    )
                    .child(div().flex().flex_col().gap_1().child(div().text_xs().text_color(rgb(theme.text_muted)).child("Provider Name")).child(self.provider_name_input.clone()))
                    .when(self.editing_provider_protocol.is_acp(), |el| {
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
                                        .child(div().text_xs().text_color(rgb(theme.text_muted)).child("ACP Command"))
                                        .child(self.acp_command_input.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(div().text_xs().text_color(rgb(theme.text_muted)).child("Arguments (optional)"))
                                        .child(self.acp_args_input.clone()),
                                ),
                        )
                    })
                    .when(!self.editing_provider_protocol.is_acp(), |el| {
                        el.child(div().flex().flex_col().gap_1().child(div().text_xs().text_color(rgb(theme.text_muted)).child("Base URL")).child(self.base_url_input.clone()))
                            .child(div().flex().flex_col().gap_1().child(div().text_xs().text_color(rgb(theme.text_muted)).child("API Key")).child(self.api_key_input.clone()))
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
                                            .child(div().text_xs().text_color(rgb(theme.text_muted)).child("Context Window"))
                                            .child(self.context_window_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(div().text_xs().text_color(rgb(theme.text_muted)).child("Max Output Tokens"))
                                            .child(self.max_output_tokens_input.clone()),
                                    ),
                            )
                    })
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
                                    .child(div().text_xs().text_color(rgb(theme.text_muted)).child(if self.editing_provider_protocol.is_acp() {
                                        "Models / Modes (optional, comma-separated)"
                                    } else {
                                        "Models (comma-separated)"
                                    }))
                                    .child(
                                        div()
                                            .id("fetch-provider-models-btn")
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
                                            .text_size(px(11.0))
                                            .text_color(if fetching { rgb(theme.accent) } else { rgb(theme.text_secondary) })
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.fetch_provider_models_for_form(cx)))
                                            .child(if fetching { icon_rotated(Icon::Loader, 11.5, theme.accent, spin_rad) } else { icon(Icon::RefreshCw, 11.5, theme.text_muted) })
                                            .child(if fetching {
                                                if self.editing_provider_protocol.is_acp() { "Probing..." } else { "Fetching..." }
                                            } else if self.editing_provider_protocol.is_acp() {
                                                "Probe ACP"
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
                                        .child(div().text_size(px(10.5)).text_color(rgb(theme.text_muted)).child(format!("Discovered models (click to toggle, showing {} of {}):", self.discovered_models.len().min(24), self.discovered_models.len())))
                                        .child(discovered_chips),
                                )
                            }),
                    ),
            )
    }

    fn render_settings_mesh(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let target_id = self.settings_target_env_id.clone();
        let target_name = self.env_display_name(&target_id);
        let st = self.env_live_state(&target_id);
        let is_active = target_id == self.active_env_id;
        let profile = st
            .and_then(|s| s.profile.as_ref())
            .or_else(|| is_active.then_some(self.profile.as_ref()).flatten());
        let islands_len = st
            .map(|s| s.islands.len())
            .unwrap_or_else(|| if is_active { self.islands.len() } else { 0 });
        let remote_listen = st.and_then(|s| s.remote_listen_addr.clone());
        let online = st.is_some_and(|s| s.status.is_connected()) || (is_active && self.daemon_online);
        let presence_list: Vec<_> = st
            .map(|s| s.presence.clone())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| if is_active { self.presence.clone() } else { vec![] });

        let whale_id = profile.map_or_else(
            || "Daemon starting or offline…".into(),
            |p| p.whale_id.to_string(),
        );
        let whale_copy = whale_id.clone();
        let pair_env_id = target_id.clone();

        let mut presence_rows = div().flex().flex_col().gap_1p5();
        if presence_list.is_empty() {
            presence_rows = presence_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("No active Ocean peers discovered yet."),
            );
        } else {
            for ev in &presence_list {
                let (state_text, dot) = match ev.activity {
                    WhaleActivity::DivingIn => ("Joined", theme.accent),
                    WhaleActivity::Idle => ("Idle", theme.success),
                    WhaleActivity::DeepThinking => ("Reasoning", 0x818cf8),
                    WhaleActivity::Working => ("Working", theme.success),
                    WhaleActivity::AwaitingApproval => ("Approval Needed", theme.warning),
                    WhaleActivity::ServingInference => ("Serving Inference", 0x22d3ee),
                };
                presence_rows = presence_rows.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(theme.surface_raised))
                        .border_1()
                        .border_color(rgb(theme.border))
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
                                .child(div().size(px(6.5)).rounded_full().bg(rgb(dot)))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.text))
                                        .child(ev.profile.display_name.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .child(format!("{}...", ev.profile.whale_id.short())),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.text_secondary))
                                .child(state_text),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                settings_card(theme)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child(format!("Whale Identity & Transport · {target_name}")))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .id("copy-pairing-uri-btn")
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
                                            .text_xs()
                                            .text_color(rgb(theme.text_secondary))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.copy_server_pairing_uri(
                                                        pair_env_id.clone(),
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(icon(Icon::Link, 11.5, theme.accent))
                                            .child("Copy Pairing URI"),
                                    )
                                    .child(
                                        icon_btn_hover("copy-whale-id", 26.0, theme.row_hover)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            whale_copy.clone(),
                                                        ),
                                                    );
                                                    this.show_toast(
                                                        "Copied WhaleId to clipboard.",
                                                        false,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(icon(Icon::Copy, 13.5, theme.text_muted)),
                                    ),
                            ),
                    )
                    .child(div().w_full().min_w_0().truncate().text_xs().text_color(rgb(theme.text_muted)).child(whale_id))
                    .child(div().text_xs().text_color(rgb(theme.text_faint)).child(format!(
                        "Status: {} · Connected Islands: {} · Remote TCP: {} · Transport: Iroh QUIC + TLS 1.3",
                        if online { "Online" } else { "Offline" },
                        islands_len,
                        remote_listen.as_deref().unwrap_or("disabled (`dive up --remote`)"),
                    ))),
            )
            .child(
                settings_card(theme)
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.text)).child("Active Ocean Nodes"))
                    .child(presence_rows),
            )
    }

    fn render_settings_access(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let target_id = self.settings_target_env_id.clone();
        let target_name = self.env_display_name(&target_id);
        let st = self.env_live_state(&target_id);
        let is_active = target_id == self.active_env_id;
        let peers_list: Vec<_> = st
            .map(|s| s.peers.clone())
            .unwrap_or_else(|| if is_active { self.peers.clone() } else { vec![] });
        let approvals_list: Vec<_> = st
            .map(|s| s.approvals.clone())
            .unwrap_or_else(|| if is_active { self.approvals.clone() } else { vec![] });

        let mut peer_rows = div().flex().flex_col().gap_2();
        if peers_list.is_empty() {
            peer_rows = peer_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(format!(
                        "Zero-trust default on {target_name}: no external peers are authorized."
                    )),
            );
        } else {
            for grant in &peers_list {
                let peer_rev = grant.peer.clone();
                let caps = grant
                    .capabilities
                    .iter()
                    .map(|c| match c {
                        Capability::Presence => "Presence",
                        Capability::Inference => "Inference",
                        Capability::Collaborate => "Collaborate",
                        Capability::Delegate => "Delegate",
                    })
                    .collect::<Vec<_>>()
                    .join(" · ");
                peer_rows = peer_rows.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(theme.surface_raised))
                        .border_1()
                        .border_color(rgb(theme.border))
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
                                        .text_color(rgb(theme.text))
                                        .child(format!("{}...", grant.peer.short())),
                                )
                                .child(div().text_xs().text_color(rgb(theme.accent)).child(caps)),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("revoke-{}", grant.peer.short())))
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(rgb(theme.error_surface))
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(theme.error))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.revoke_peer(peer_rev.clone(), cx)
                                    }),
                                )
                                .child("Revoke"),
                        ),
                );
            }
        }

        let mut approval_rows = div().flex().flex_col().gap_2();
        let pending: Vec<_> = approvals_list
            .iter()
            .filter(|(_, d)| *d == ApprovalDecision::Pending)
            .collect();
        if pending.is_empty() {
            approval_rows = approval_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("No pending remote execution approvals."),
            );
        } else {
            for (req, _) in pending {
                let id = req.id;
                approval_rows = approval_rows.child(
                    div()
                        .p_3()
                        .rounded_lg()
                        .bg(rgb(theme.surface_raised))
                        .border_1()
                        .border_color(rgb(theme.warning))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.text))
                                .child(format!("{} — {}", req.action, req.summary)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("app-ok-{id}")))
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
                                                    id,
                                                    ApprovalDecision::Approved,
                                                    cx,
                                                )
                                            }),
                                        )
                                        .child("Approve"),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("app-no-{id}")))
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
                                                    id,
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

        let grant_btn =
            |id: &'static str, label: &'static str, role: RolePreset, cx: &mut Context<Self>| {
                div()
                    .id(id)
                    .px_3()
                    .py_1p5()
                    .rounded_lg()
                    .bg(rgb(theme.surface_raised))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.text))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, w, cx| this.grant_peer_role(role, w, cx)),
                    )
                    .child(label)
            };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                settings_card(theme)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme.text))
                            .child("Zero-Trust Peer Capabilities"),
                    )
                    .child(peer_rows)
                    .child(self.peer_input.clone())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(grant_btn(
                                "ocean-grant-infer",
                                "Grant Inference",
                                RolePreset::InferenceOnly,
                                cx,
                            ))
                            .child(grant_btn(
                                "ocean-grant-collab",
                                "Grant Collaborate",
                                RolePreset::Collaborator,
                                cx,
                            ))
                            .child(grant_btn(
                                "ocean-grant-delegate",
                                "Grant Delegate",
                                RolePreset::TrustedDelegate,
                                cx,
                            )),
                    ),
            )
            .child(
                settings_card(theme)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme.text))
                            .child("Host Approvals"),
                    )
                    .child(approval_rows),
            )
    }
}

use super::helpers::*;
use super::ui_kit::{icon_btn, pill_switch, settings_card};
use super::*;
use crate::icons::{Icon, icon, icon_rotated};
use crate::keybindings::{KeybindingAction, format_keystroke_display};
use dive_proto::{
    ApprovalDecision, Capability, ProviderPreset, ProviderProtocol, ReasoningEffort, RolePreset,
    SandboxMode, WhaleActivity, builtin_provider_presets, find_provider_preset,
};
use gpui::{
    ClipboardItem, Context, Div, FontWeight, MouseButton, SharedString, Stateful, div, prelude::*,
    px, rgb, rgba,
};
use std::collections::HashSet;

fn seg_strip() -> Div {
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
}

fn seg_btn(id: impl Into<SharedString>, label: &'static str, selected: bool, warn: bool) -> Stateful<Div> {
    let bg = if selected && warn {
        rgb(0x3a2410)
    } else if selected {
        rgb(0x252a38)
    } else {
        rgba(0x00000000)
    };
    let fg = if selected && warn {
        rgb(0xfbbf24)
    } else if selected {
        rgb(0xf3f4f6)
    } else {
        rgb(0x9ca3af)
    };
    div()
        .id(id.into())
        .px_2p5()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .bg(bg)
        .hover(move |s| s.bg(if selected { bg } else { rgb(0x1a1d27) }))
        .text_xs()
        .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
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
    control: impl IntoElement,
) -> Div {
    div()
        .px_4()
        .py_3p5()
        .when(border_bottom, |el| el.border_b_1().border_color(rgb(0x20232e)))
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
                .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xf3f4f6)).child(title))
                .child(div().text_xs().text_color(rgb(desc_color)).child(desc.into())),
        )
        .child(control)
}

impl DiveApp {
    pub(super) fn render_settings_modal(&self, active_tab: SettingsTab, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_item = |tab: SettingsTab, tab_icon: Icon, label: &'static str, cx: &mut Context<Self>| {
            let sel = active_tab == tab;
            div()
                .id(SharedString::from(format!("settings-tab-{label}")))
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .bg(if sel { rgb(0x232631) } else { rgba(0x00000000) })
                .hover(move |s| s.bg(if sel { rgb(0x232631) } else { rgb(0x1a1c24) }))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .text_xs()
                .font_weight(if sel { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                .text_color(if sel { rgb(0xf3f4f6) } else { rgb(0x9ca3af) })
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                    this.settings_open = Some(tab);
                    cx.notify();
                }))
                .child(icon(tab_icon, 13.5, if sel { 0xf3f4f6 } else { 0x6b7280 }))
                .child(label)
        };
        let rail_lbl = |t: &'static str| {
            div().px_2p5().pt_3().pb_1().text_size(px(11.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(0x6b7280)).child(t)
        };

        let body = match active_tab {
            SettingsTab::General => self.render_settings_general(cx).into_any_element(),
            SettingsTab::Keybindings => self.render_shortcuts_card(cx).into_any_element(),
            SettingsTab::Models => self.render_settings_models(cx).into_any_element(),
            SettingsTab::Ocean => self.render_settings_ocean(cx).into_any_element(),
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
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                cx.stop_propagation();
                this.set_settings_open(None, cx);
                this.focus_prompt(w, cx);
            }))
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
                    .bg(rgb(0x111216))
                    .border_1()
                    .border_color(rgba(0xffffff1a))
                    .shadow_2xl()
                    .flex()
                    .flex_row()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                            .child(tab_item(SettingsTab::Keybindings, Icon::Keyboard, "Keybindings", cx))
                            .child(rail_lbl("Agents"))
                            .child(tab_item(SettingsTab::Models, Icon::Layers, "Models", cx))
                            .child(rail_lbl("Connections"))
                            .child(tab_item(SettingsTab::Ocean, Icon::Globe, "Ocean & Dive", cx)),
                    )
                    .child(
                        div()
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
                                            .child(div().text_color(rgb(0x6b7280)).child("Settings"))
                                            .child(div().text_color(rgb(0x4b5563)).child("/"))
                                            .child(div().font_weight(FontWeight::MEDIUM).text_color(rgb(0xf3f4f6)).child(active_tab.title())),
                                    )
                                    .child(
                                        icon_btn("close-settings-x", 26.0)
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                                                this.set_settings_open(None, cx);
                                                this.focus_prompt(w, cx);
                                            }))
                                            .child(icon(Icon::X, 14.0, 0x9ca3af)),
                                    ),
                            )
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
                                        .border_color(if is_err { rgba(0xef444455) } else { rgba(0x3b82f644) })
                                        .text_xs()
                                        .text_color(if is_err { rgb(0xfca5a5) } else { rgb(0xbfdbfe) })
                                        .child(msg),
                                )
                            })
                            .child(
                                div()
                                    .id("settings-content-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .overflow_y_scroll()
                                    .px_7()
                                    .py_5()
                                    .child(div().w_full().min_w_0().flex().flex_col().gap_5().child(body)),
                            ),
                    ),
            )
    }

    fn render_settings_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let group = |title: &'static str, card: Div| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child(title))
                .child(card.rounded_xl().bg(rgb(0x16181f)).border_1().border_color(rgb(0x232632)).flex().flex_col())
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
                        0x6b7280,
                        true,
                        seg_strip()
                            .child(
                                seg_btn("mode-Subtle", "Subtle", self.message_style == MessageStyle::Subtle, false)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.message_style = MessageStyle::Subtle;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                seg_btn("mode-Standard", "Standard", self.message_style == MessageStyle::Standard, false)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.message_style = MessageStyle::Standard;
                                        cx.notify();
                                    })),
                            ),
                    ))
                    .child(settings_row(
                        "Expand reasoning by default",
                        "Automatically expand DeepSeek reasoning blocks in threads.",
                        0x6b7280,
                        false,
                        pill_switch("toggle-default-reasoning", self.expand_reasoning_by_default).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.expand_reasoning_by_default = !this.expand_reasoning_by_default;
                                this.expanded_items.clear();
                                cx.notify();
                            }),
                        ),
                    )),
            ))
            .child(group(
                "Sidebar",
                div()
                    .child(settings_row(
                        "Sidebar view",
                        "Settled shows flat Working cards & collapsible Settled history; Projects groups by folder.",
                        0x6b7280,
                        true,
                        seg_strip()
                            .child(
                                seg_btn("sidebar-view-Settled", "Settled", self.sidebar_view_mode == SidebarViewMode::Settled, false)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.sidebar_view_mode = SidebarViewMode::Settled;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                seg_btn("sidebar-view-Projects", "Projects", self.sidebar_view_mode == SidebarViewMode::Projects, false)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.sidebar_view_mode = SidebarViewMode::Projects;
                                        cx.notify();
                                    })),
                            ),
                    ))
                    .child(settings_row(
                        "Show sidebar",
                        "Toggle session navigation rail on the left (⌘B).",
                        0x6b7280,
                        false,
                        pill_switch("toggle-sidebar-setting", self.sidebar_open).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.set_sidebar_open(!this.sidebar_open, cx)),
                        ),
                    )),
            ))
    }

    fn render_shortcuts_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
                    .border_color(rgb(0x1d202b))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(0xd1d5db)).child(action.label()))
                            .when(is_custom, |el| el.child(badge("Custom", 0x172554, 0x93c5fd))),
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
                                    icon_btn(format!("kb-reset-{}", action.id()), 22.0)
                                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.reset_keybinding(action, cx)))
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
                                    .bg(if is_rec { rgb(0x1e3a5f) } else { rgb(0x11131a) })
                                    .border_1()
                                    .border_color(if is_rec { rgb(0x3b82f6) } else { rgb(0x252836) })
                                    .hover(move |s| s.bg(if is_rec { rgb(0x1e3a5f) } else { rgb(0x1b1f2c) }))
                                    .text_size(px(11.0))
                                    .text_color(if is_rec { rgb(0xbfdbfe) } else { rgb(0xd1d5db) })
                                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| {
                                        if this.recording_keybinding == Some(action) {
                                            this.recording_keybinding = None;
                                        } else {
                                            this.recording_keybinding = Some(action);
                                            w.focus(&this.focus_handle, cx);
                                        }
                                        cx.notify();
                                    }))
                                    .child(if is_rec { "Press shortcut... (Esc to cancel)".into() } else { display }),
                            ),
                    ),
            );
        }

        let builtins = [
            ("Back to workspace / dismiss", "Esc"),
            ("Send message / run command", "Enter / ⌘ Enter"),
            ("Switch session or settings tab 1–4", "⌘ 1 · ⌘ 2 · ⌘ 3 · ⌘ 4"),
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
                    .border_color(rgb(0x1d202b))
                    .child(div().text_xs().text_color(rgb(0x9ca3af)).child(action))
                    .child(div().px_2().py_0p5().rounded_md().bg(rgb(0x11131a)).border_1().border_color(rgb(0x222532)).text_size(px(10.5)).text_color(rgb(0x6b7280)).child(keys)),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                settings_card()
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
                                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Custom Shortcuts"))
                                    .child(div().text_xs().text_color(rgb(0x6b7280)).child("Click any keycap to record a new shortcut (requires ⌘, ⌃, ⌥, or F-key).")),
                            )
                            .when(self.keybindings.has_any_custom(), |el| {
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
                                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.reset_all_keybindings(cx)))
                                        .child(icon(Icon::RotateCcw, 11.5, 0x9ca3af))
                                        .child("Reset all"),
                                )
                            }),
                    )
                    .child(custom_rows),
            )
            .child(
                settings_card()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Built-in Editing & Navigation"))
                    .child(builtin_list),
            )
    }

    fn render_settings_models(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current_effort = self.runtime_settings.reasoning_effort;
        let current_sandbox = self.runtime_settings.sandbox_mode;
        let active_pid = self.runtime_settings.active_provider_id.clone();
        let active_model = self.runtime_settings.active_model.clone();
        let can_delete = self.runtime_settings.providers.len() > 1;

        let mut provider_cards = div().flex().flex_col().gap_2();
        for p in &self.runtime_settings.providers {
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
                        .bg(if sel { rgb(0x1e3a5f) } else { rgb(0x1b1e29) })
                        .border_1()
                        .border_color(if sel { rgb(0x3b82f6) } else { rgb(0x282c3c) })
                        .hover(move |s| s.bg(if sel { rgb(0x1e3a5f) } else { rgb(0x232736) }))
                        .text_size(px(11.0))
                        .text_color(if sel { rgb(0xbfdbfe) } else { rgb(0xd1d5db) })
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                            this.select_provider(pid_c.clone(), Some(m_c.clone()), false, cx);
                        }))
                        .child(m.clone()),
                );
            }

            let (key_lbl, key_col) = if p.has_api_key {
                ("Key saved", 0x34d399)
            } else if is_local {
                ("Local", 0x38bdf8)
            } else {
                ("No key", 0x6b7280)
            };

            provider_cards = provider_cards.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(if is_active { rgb(0x181c26) } else { rgb(0x13151c) })
                    .border_1()
                    .border_color(if is_editing { rgb(0x3b82f6) } else if is_active { rgb(0x2f3b54) } else { rgb(0x212430) })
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
                                    .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child(p.name.clone()))
                                    .when(is_active, |el| el.child(badge("Active", 0x172554, 0x93c5fd)))
                                    .when(p.protocol == ProviderProtocol::Anthropic, |el| el.child(badge("Anthropic API", 0x2a1f3d, 0xc4b5fd)))
                                    .when(p.preset_id.is_none(), |el| el.child(badge("Custom", 0x20232f, 0x9ca3af)))
                                    .child(div().text_size(px(10.0)).text_color(rgb(key_col)).child(key_lbl)),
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
                                                .id(SharedString::from(format!("use-prov-{}", p.id)))
                                                .px_2()
                                                .py_0p5()
                                                .rounded_md()
                                                .bg(rgb(0x1f2433))
                                                .hover(|s| s.bg(rgb(0x282f42)))
                                                .cursor_pointer()
                                                .text_size(px(11.0))
                                                .text_color(rgb(0xd1d5db))
                                                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.select_provider(pid_use.clone(), None, false, cx)))
                                                .child("Use"),
                                        )
                                    })
                                    .child(
                                        icon_btn(format!("edit-prov-{}", p.id), 24.0)
                                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| this.load_provider_into_form(&p_edit, w, cx)))
                                            .child(icon(Icon::Pencil, 12.5, 0x9ca3af)),
                                    )
                                    .when(can_delete, |el| {
                                        el.child(
                                            icon_btn(format!("del-prov-{}", p.id), 24.0)
                                                .hover(|s| s.bg(rgb(0x3a1b20)))
                                                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.delete_provider(pid_del.clone(), cx)))
                                                .child(icon(Icon::Trash, 12.5, 0xf87171)),
                                        )
                                    }),
                            ),
                    )
                    .child(div().w_full().min_w_0().truncate().text_size(px(11.0)).text_color(rgb(0x6b7280)).child(p.base_url.clone()))
                    .child(model_chips),
            );
        }

        let current_filter = self.provider_preset_filter;
        let is_adding_custom = self.editing_provider_id.is_none() && self.editing_provider_preset_id.is_none();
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
                        let added = self.runtime_settings.providers.iter().any(|p| p.preset_id.as_deref() == Some(preset.id.as_str()) || p.id == preset.id);
                        let sel = self.editing_provider_id.is_none() && self.editing_provider_preset_id.as_deref() == Some(preset.id.as_str());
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
                                .bg(if sel { rgb(0x1b2336) } else { rgb(0x13151d) })
                                .border_1()
                                .border_color(if sel { rgb(0x3b82f6) } else if added { rgb(0x252c3b) } else { rgb(0x202330) })
                                .hover(|s| s.bg(rgb(0x1a1e2c)))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| this.select_provider_preset(&click, w, cx)))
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
                                                .child(div().truncate().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xf3f4f6)).child(preset.name.clone()))
                                                .when(preset.protocol == ProviderProtocol::Anthropic, |el| el.child(badge("Anthropic", 0x2a1f3d, 0xc4b5fd))),
                                        )
                                        .child(if added {
                                            div().flex_shrink_0().flex().flex_row().items_center().gap_0p5().text_size(px(10.0)).text_color(rgb(0x34d399)).child(icon(Icon::Check, 11.0, 0x34d399)).child("Added").into_any_element()
                                        } else {
                                            icon(Icon::Plus, 12.0, 0x6b7280).into_any_element()
                                        }),
                                )
                                .child(div().w_full().min_w_0().truncate().text_size(px(10.5)).text_color(rgb(0x6b7280)).child(preset.description.clone())),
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
                                .bg(if is_adding_custom { rgb(0x1b2336) } else { rgb(0x141722) })
                                .border_1()
                                .border_color(if is_adding_custom { rgb(0x3b82f6) } else { rgb(0x2c3347) })
                                .hover(|s| s.bg(rgb(0x1c2130)))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.start_custom_provider_form(w, cx)))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(icon(Icon::Plus, 12.5, 0x60a5fa))
                                        .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0x93c5fd)).child("Custom Provider")),
                                )
                                .child(div().w_full().min_w_0().truncate().text_size(px(10.5)).text_color(rgb(0x6b7280)).child("Any OpenAI-compatible or Anthropic URL")),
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
            (Some(id), _) => format!("Edit Provider ({id})"),
            (None, Some(pid)) => format!("Add {}", find_provider_preset(pid).map_or_else(|| pid.clone(), |p| p.name)),
            (None, None) => "Add Custom Provider".into(),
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
                    .bg(if in_input { rgb(0x1e3a5f) } else { rgb(0x141721) })
                    .border_1()
                    .border_color(if in_input { rgb(0x3b82f6) } else { rgb(0x282c3c) })
                    .hover(move |s| s.bg(if in_input { rgb(0x1e3a5f) } else { rgb(0x202536) }))
                    .text_size(px(10.5))
                    .text_color(if in_input { rgb(0xbfdbfe) } else { rgb(0x9ca3af) })
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| this.toggle_discovered_model_in_form(m_c.clone(), w, cx)))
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
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Execution"))
                    .child(
                        div()
                            .rounded_xl()
                            .bg(rgb(0x16181f))
                            .border_1()
                            .border_color(rgb(0x232632))
                            .flex()
                            .flex_col()
                            .child(settings_row(
                                "Reasoning effort",
                                "Controls thinking depth sent to reasoning-capable models.",
                                0x6b7280,
                                true,
                                seg_strip().children(ReasoningEffort::ALL.into_iter().map(|e| {
                                    seg_btn(format!("set-effort-{}", e.label()), e.label(), current_effort == e, false)
                                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_reasoning_effort(e, false, cx)))
                                })),
                            ))
                            .child(settings_row(
                                "Sandbox mode",
                                current_sandbox.description(),
                                if current_sandbox == SandboxMode::FullAccess { 0xfbbf24 } else { 0x6b7280 },
                                false,
                                seg_strip().children(SandboxMode::ALL.into_iter().map(|m| {
                                    seg_btn(format!("set-sandbox-{}", m.label()), m.label(), current_sandbox == m, m == SandboxMode::FullAccess)
                                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_sandbox_mode(m, false, cx)))
                                })),
                            )),
                    ),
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
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child(format!("Configured Providers ({})", self.runtime_settings.providers.len())))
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
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.start_custom_provider_form(w, cx)))
                                    .child(icon(Icon::Plus, 12.5, 0xd1d5db))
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
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Add Provider"))
                            .child(seg_strip().children(ProviderPresetFilter::ALL.into_iter().map(|f| {
                                seg_btn(format!("preset-filter-{}", f.label()), f.label(), current_filter == f, false)
                                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                        this.provider_preset_filter = f;
                                        cx.notify();
                                    }))
                            }))),
                    )
                    .child(preset_grid),
            )
            .child(
                settings_card()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child(form_heading))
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
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.save_provider_form(w, cx)))
                                    .child("Save & Activate"),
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
                                    .child(div().text_xs().text_color(rgb(0x9ca3af)).child("API Protocol"))
                                    .child(seg_strip().children(ProviderProtocol::ALL.into_iter().map(|proto| {
                                        seg_btn(format!("set-proto-{}", proto.short_label()), proto.label(), self.editing_provider_protocol == proto, false)
                                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_editing_provider_protocol(proto, cx)))
                                    }))),
                            )
                            .child(div().text_size(px(10.5)).text_color(rgb(0x6b7280)).child(self.editing_provider_protocol.description())),
                    )
                    .child(div().flex().flex_col().gap_1().child(div().text_xs().text_color(rgb(0x9ca3af)).child("Provider Name")).child(self.provider_name_input.clone()))
                    .child(div().flex().flex_col().gap_1().child(div().text_xs().text_color(rgb(0x9ca3af)).child("Base URL")).child(self.base_url_input.clone()))
                    .child(div().flex().flex_col().gap_1().child(div().text_xs().text_color(rgb(0x9ca3af)).child("API Key")).child(self.api_key_input.clone()))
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
                                    .child(div().text_xs().text_color(rgb(0x9ca3af)).child("Models (comma-separated)"))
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
                                            .text_color(if fetching { rgb(0x93c5fd) } else { rgb(0xd1d5db) })
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.fetch_provider_models_for_form(cx)))
                                            .child(if fetching { icon_rotated(Icon::Loader, 11.5, 0x60a5fa, spin_rad) } else { icon(Icon::RefreshCw, 11.5, 0x9ca3af) })
                                            .child(if fetching { "Fetching..." } else { "Fetch Models" }),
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
                                        .child(div().text_size(px(10.5)).text_color(rgb(0x6b7280)).child(format!("Discovered models (click to toggle, showing {} of {}):", self.discovered_models.len().min(24), self.discovered_models.len())))
                                        .child(discovered_chips),
                                )
                            }),
                    ),
            )
    }

    fn render_settings_ocean(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let whale_id = self.profile.as_ref().map_or_else(|| "Daemon starting...".into(), |p| p.whale_id.to_string());
        let whale_copy = whale_id.clone();

        let mut presence_rows = div().flex().flex_col().gap_1p5();
        if self.presence.is_empty() {
            presence_rows = presence_rows.child(div().text_xs().text_color(rgb(0x6b7280)).child("No active Ocean peers discovered yet."));
        } else {
            for ev in &self.presence {
                let (state_text, dot) = match ev.activity {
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
                                .child(div().size(px(6.5)).rounded_full().bg(rgb(dot)))
                                .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xf3f4f6)).child(ev.profile.display_name.clone()))
                                .child(div().text_xs().text_color(rgb(0x6b7280)).child(format!("{}...", ev.profile.whale_id.short()))),
                        )
                        .child(div().text_xs().text_color(rgb(0x9ca3af)).child(state_text)),
                );
            }
        }

        let mut peer_rows = div().flex().flex_col().gap_2();
        if self.peers.is_empty() {
            peer_rows = peer_rows.child(div().text_xs().text_color(rgb(0x6b7280)).child("Zero-trust default: no external peers are authorized."));
        } else {
            for grant in &self.peers {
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
                                .child(div().text_xs().text_color(rgb(0xe5e7eb)).child(format!("{}...", grant.peer.short())))
                                .child(div().text_xs().text_color(rgb(0x93c5fd)).child(caps)),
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
                                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.revoke_peer(peer_rev.clone(), cx)))
                                .child("Revoke"),
                        ),
                );
            }
        }

        let mut approval_rows = div().flex().flex_col().gap_2();
        let pending: Vec<_> = self.approvals.iter().filter(|(_, d)| *d == ApprovalDecision::Pending).collect();
        if pending.is_empty() {
            approval_rows = approval_rows.child(div().text_xs().text_color(rgb(0x6b7280)).child("No pending remote execution approvals."));
        } else {
            for (req, _) in pending {
                let id = req.id;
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
                        .child(div().text_xs().text_color(rgb(0xfde68a)).child(format!("{} — {}", req.action, req.summary)))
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
                                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.decide_approval(id, ApprovalDecision::Approved, cx)))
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
                                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.decide_approval(id, ApprovalDecision::Denied, cx)))
                                        .child("Deny"),
                                ),
                        ),
                );
            }
        }

        let grant_btn = |id: &'static str, label: &'static str, role: RolePreset, bg: u32, hv: u32, fg: u32, cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_3()
                .py_1p5()
                .rounded_lg()
                .bg(rgb(bg))
                .hover(move |s| s.bg(rgb(hv)))
                .cursor_pointer()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(fg))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| this.grant_peer_role(role, w, cx)))
                .child(label)
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                settings_card()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Dive Whale Identity & Ocean Mesh"))
                            .child(
                                icon_btn("copy-whale-id", 26.0)
                                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(whale_copy.clone()));
                                        this.show_toast("Copied WhaleId to clipboard.", false, cx);
                                    }))
                                    .child(icon(Icon::Copy, 13.5, 0x9ca3af)),
                            ),
                    )
                    .child(div().w_full().min_w_0().truncate().text_xs().text_color(rgb(0x9ca3af)).child(whale_id))
                    .child(div().text_xs().text_color(rgb(0x6b7280)).child(format!(
                        "Status: {} · Connected Islands: {} · Transport: Iroh QUIC + TLS 1.3",
                        if self.daemon_online { "Online" } else { "Starting" },
                        self.islands.len()
                    ))),
            )
            .child(
                settings_card()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Active Ocean Nodes"))
                    .child(presence_rows),
            )
            .child(
                settings_card()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Zero-Trust Peer Capabilities"))
                    .child(peer_rows)
                    .child(self.peer_input.clone())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(grant_btn("ocean-grant-infer", "Grant Inference", RolePreset::InferenceOnly, 0x1b2436, 0x232f47, 0x93c5fd, cx))
                            .child(grant_btn("ocean-grant-collab", "Grant Collaborate", RolePreset::Collaborator, 0x142a24, 0x1a3830, 0x6ee7b7, cx))
                            .child(grant_btn("ocean-grant-delegate", "Grant Delegate", RolePreset::TrustedDelegate, 0x261d34, 0x322645, 0xc4b5fd, cx)),
                    ),
            )
            .child(
                settings_card()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Host Approvals"))
                    .child(approval_rows),
            )
    }
}

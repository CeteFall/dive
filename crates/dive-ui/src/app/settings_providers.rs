use super::helpers::*;
use super::ui_kit::icon_btn_hover;
use super::*;
use crate::icons::{Icon, icon, icon_rotated};
use dive_proto::{
    ProviderPreset, ProviderProtocol, builtin_provider_presets, find_provider_preset,
};
use gpui::{
    Context, Div, FontWeight, MouseButton, SharedString, Stateful, div, prelude::*, px, rgb, rgba,
};
use std::collections::HashSet;

fn badge(label: impl Into<SharedString>, bg: u32, fg: u32) -> Div {
    div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .bg(rgb(bg))
        .text_size(px(10.0))
        .text_color(rgb(fg))
        .child(label.into())
}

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
    theme: ThemePalette,
) -> Stateful<Div> {
    let bg = if selected {
        rgb(theme.row_active)
    } else {
        rgba(0x00000000)
    };
    let fg = if selected {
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

impl DiveApp {
    pub(super) fn render_settings_providers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let target_name = self.env_display_name(&self.settings_target_env_id);
        let target_rt = self.settings_target_runtime();
        let active_pid = target_rt.active_provider_id.clone();
        let active_model = target_rt.active_model.clone();
        let can_delete = target_rt.providers.len() > 1;
        let primary_btn_bg = if theme.is_dark { 0xf4f4f5 } else { 0x18181b };
        let primary_btn_hover = if theme.is_dark { 0xe4e4e7 } else { 0x27272a };
        let primary_btn_fg = if theme.is_dark { 0x09090b } else { 0xffffff };

        let mut rows = div()
            .rounded_xl()
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_col();

        if target_rt.providers.is_empty() {
            rows = rows.child(
                div()
                    .px_6()
                    .py_8()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.text))
                            .child("No providers configured"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child("Add an OpenAI, Anthropic, local model, or ACP agent harness to get started."),
                    )
                    .child(
                        div()
                            .id("empty-add-provider-btn")
                            .mt_1()
                            .px_3()
                            .py_1p5()
                            .rounded_lg()
                            .bg(rgb(primary_btn_bg))
                            .hover(move |s| s.bg(rgb(primary_btn_hover)))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(primary_btn_fg))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.open_inline_add_provider(cx)),
                            )
                            .child(icon(Icon::Plus, 12.0, primary_btn_fg))
                            .child("Add provider"),
                    ),
            );
        } else {
            for (idx, p) in target_rt.providers.iter().enumerate() {
                let is_active = p.id == active_pid;
                let is_expanded = !self.provider_add_open
                    && self.expanded_provider_id.as_deref() == Some(p.id.as_str());
                let is_local = provider_is_local_no_key(p);
                let (pid_use, pid_del, p_toggle_row, p_toggle_btn) =
                    (p.id.clone(), p.id.clone(), p.clone(), p.clone());

                let mut model_chips = div().flex().flex_row().flex_wrap().gap_1p5();
                for m in &p.models {
                    let sel = is_active && *m == active_model;
                    let proto_override = (!p.protocol.is_acp())
                        .then(|| p.model_protocols.get(m).copied())
                        .flatten()
                        .filter(|&ov| !ov.is_acp() && ov != p.protocol);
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
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.0))
                            .text_color(if sel {
                                rgb(theme.accent)
                            } else {
                                rgb(theme.text_secondary)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.select_provider_for_settings(
                                        pid_c.clone(),
                                        Some(m_c.clone()),
                                        cx,
                                    );
                                }),
                            )
                            .when(sel, |el| el.child(icon(Icon::Check, 10.5, theme.accent)))
                            .child(m.clone())
                            .when_some(proto_override, |el, ov| {
                                el.child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(if sel {
                                            rgb(theme.accent)
                                        } else {
                                            rgb(theme.text_faint)
                                        })
                                        .child(format!("· {}", ov.compact_label())),
                                )
                            }),
                    );
                }

                let (status_lbl, status_col) = if p.protocol.is_acp() {
                    ("ACP stdio", theme.accent)
                } else if p.has_api_key {
                    ("Key saved", theme.success)
                } else if is_local {
                    ("Local", theme.accent)
                } else {
                    ("No key", theme.warning)
                };

                let mut endpoint_line = if p.protocol.is_acp() {
                    let cmd = p.acp_command.as_deref().unwrap_or("(unset)");
                    if p.acp_args.is_empty() {
                        format!("$ {cmd}")
                    } else {
                        format!("$ {cmd} {}", p.acp_args.join(" "))
                    }
                } else {
                    p.base_url.clone()
                };
                if let Some(cw) = p.context_window {
                    endpoint_line.push_str(&format!(" · {} ctx", format_compact_tokens(cw)));
                }
                if let Some(mo) = p.max_output_tokens {
                    endpoint_line
                        .push_str(&format!(" · {} out", format_compact_tokens(u64::from(mo))));
                }

                rows = rows.child(
                    div()
                        .when(idx > 0, |el| {
                            el.border_t_1().border_color(rgb(theme.border_subtle))
                        })
                        .when(is_expanded, |el| el.bg(rgb(theme.surface_raised)))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id(SharedString::from(format!("prov-row-hdr-{}", p.id)))
                                .px_4()
                                .py_3()
                                .cursor_pointer()
                                .hover(move |s| {
                                    s.bg(if is_expanded {
                                        rgb(theme.surface_raised)
                                    } else {
                                        rgb(theme.row_hover)
                                    })
                                })
                                .flex()
                                .flex_col()
                                .gap_2()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, w, cx| {
                                        this.toggle_expand_provider(&p_toggle_row, w, cx);
                                    }),
                                )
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
                                                .flex_wrap()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1p5()
                                                .child(icon(
                                                    if is_expanded {
                                                        Icon::ChevronDown
                                                    } else {
                                                        Icon::ChevronRight
                                                    },
                                                    13.0,
                                                    if is_expanded {
                                                        theme.text
                                                    } else {
                                                        theme.text_muted
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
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
                                                .child(badge(
                                                    p.protocol.short_label(),
                                                    theme.surface_raised,
                                                    theme.text_muted,
                                                ))
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_1()
                                                        .pl_0p5()
                                                        .child(
                                                            div()
                                                                .size(px(5.5))
                                                                .rounded_full()
                                                                .bg(rgb(status_col)),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(11.0))
                                                                .text_color(rgb(status_col))
                                                                .child(status_lbl),
                                                        ),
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
                                                            .px_2p5()
                                                            .py_1()
                                                            .rounded_md()
                                                            .bg(rgb(theme.surface))
                                                            .border_1()
                                                            .border_color(rgb(theme.border))
                                                            .hover(move |s| {
                                                                s.bg(rgb(theme.row_hover))
                                                            })
                                                            .cursor_pointer()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(theme.text))
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                cx.listener(move |this, _, _, cx| {
                                                                    cx.stop_propagation();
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
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "edit-prov-{}",
                                                            p.id
                                                        )))
                                                        .px_2p5()
                                                        .py_1()
                                                        .rounded_md()
                                                        .bg(if is_expanded {
                                                            rgb(theme.row_active)
                                                        } else {
                                                            rgb(theme.surface)
                                                        })
                                                        .border_1()
                                                        .border_color(if is_expanded {
                                                            rgb(theme.border_strong)
                                                        } else {
                                                            rgb(theme.border)
                                                        })
                                                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                        .cursor_pointer()
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_1()
                                                        .text_xs()
                                                        .text_color(if is_expanded {
                                                            rgb(theme.text)
                                                        } else {
                                                            rgb(theme.text_secondary)
                                                        })
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, w, cx| {
                                                                cx.stop_propagation();
                                                                this.toggle_expand_provider(
                                                                    &p_toggle_btn,
                                                                    w,
                                                                    cx,
                                                                );
                                                            }),
                                                        )
                                                        .child(if is_expanded {
                                                            "Close"
                                                        } else {
                                                            "Edit"
                                                        }),
                                                )
                                                .when(can_delete, |el| {
                                                    el.child(
                                                        icon_btn_hover(
                                                            format!("del-prov-{}", p.id),
                                                            26.0,
                                                            theme.error_surface,
                                                        )
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.delete_provider(
                                                                    pid_del.clone(),
                                                                    cx,
                                                                )
                                                            }),
                                                        )
                                                        .child(icon(
                                                            Icon::Trash,
                                                            12.5,
                                                            theme.text_muted,
                                                        )),
                                                    )
                                                }),
                                        ),
                                )
                                .when(!is_expanded, |el| {
                                    el.child(
                                        div()
                                            .pl(px(19.0))
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(rgb(theme.text_muted))
                                                    .child(endpoint_line),
                                            )
                                            .when(!p.models.is_empty(), |el2| {
                                                el2.child(model_chips)
                                            }),
                                    )
                                }),
                        )
                        .when(is_expanded, |el| {
                            el.child(
                                div()
                                    .px_4()
                                    .pb_4()
                                    .pt_3()
                                    .border_t_1()
                                    .border_color(rgb(theme.border_subtle))
                                    .child(self.render_provider_inline_editor(true, cx)),
                            )
                        }),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_3p5()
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
                                    .child(format!("Providers ({})", target_rt.providers.len())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .child(format!(
                                        "Click any provider to expand details and edit on {target_name}."
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id("new-provider-btn")
                            .flex_shrink_0()
                            .px_3()
                            .py_1p5()
                            .rounded_lg()
                            .bg(rgb(primary_btn_bg))
                            .hover(move |s| s.bg(rgb(primary_btn_hover)))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(primary_btn_fg))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    if this.provider_add_open {
                                        this.collapse_provider_editors(cx);
                                    } else {
                                        this.open_inline_add_provider(cx);
                                    }
                                }),
                            )
                            .child(icon(
                                if self.provider_add_open {
                                    Icon::X
                                } else {
                                    Icon::Plus
                                },
                                12.0,
                                primary_btn_fg,
                            ))
                            .child(if self.provider_add_open {
                                "Close"
                            } else {
                                "Add provider"
                            }),
                    ),
            )
            .when(self.provider_add_open, |el| {
                el.child(self.render_inline_add_provider_card(&target_rt, &target_name, cx))
            })
            .child(rows)
            .when(!target_rt.providers.is_empty() && !self.provider_add_open, |el| {
                el.child(
                    div()
                        .id("bottom-add-provider-btn")
                        .w_full()
                        .py_2()
                        .rounded_xl()
                        .bg(rgb(theme.surface))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap_1p5()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.text_secondary))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.open_inline_add_provider(cx)),
                        )
                        .child(icon(Icon::Plus, 12.5, theme.text_muted))
                        .child("Add provider"),
                )
            })
    }

    fn render_inline_add_provider_card(
        &self,
        target_rt: &RuntimeSettingsSnapshot,
        target_name: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let mode = self.provider_add_mode;
        let show_preset_grid = mode == ProviderAddMode::Preset && !self.provider_preset_selected;

        let preset_title = self
            .editing_provider_preset_id
            .as_deref()
            .and_then(find_provider_preset)
            .map(|p| p.name);

        let body: gpui::AnyElement = if show_preset_grid {
            let current_filter = self.provider_preset_filter;
            let presets: Vec<ProviderPreset> = builtin_provider_presets()
                .into_iter()
                .filter(|p| current_filter.matches(p.category))
                .collect();

            let mut preset_grid = div().flex().flex_col().gap_2();
            for pair in presets.chunks(2) {
                let mut row = div().flex().flex_row().gap_2().w_full();
                for preset in pair {
                    let added = target_rt.providers.iter().any(|p| {
                        p.preset_id.as_deref() == Some(preset.id.as_str()) || p.id == preset.id
                    });
                    let click = preset.clone();
                    row = row.child(
                        div()
                            .id(SharedString::from(format!("preset-tile-{}", preset.id)))
                            .flex_1()
                            .min_w_0()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .cursor_pointer()
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(if added {
                                rgb(theme.border_strong)
                            } else {
                                rgb(theme.border)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_col()
                            .gap_0p5()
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
                                                        theme.surface_raised,
                                                        theme.text_muted,
                                                    ))
                                                },
                                            )
                                            .when(preset.protocol == ProviderProtocol::Acp, |el| {
                                                el.child(badge(
                                                    "ACP",
                                                    theme.accent_surface,
                                                    theme.accent,
                                                ))
                                            }),
                                    )
                                    .child(if added {
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(10.5))
                                            .text_color(rgb(theme.success))
                                            .child(icon(Icon::Check, 11.0, theme.success))
                                            .child("Edit")
                                            .into_any_element()
                                    } else {
                                        icon(Icon::Plus, 12.0, theme.text_muted).into_any_element()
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
                if pair.len() == 1 {
                    row = row.child(div().flex_1().min_w_0());
                }
                preset_grid = preset_grid.child(row);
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
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.text_muted))
                                .child("Pick a preset to pre-fill URL, protocol, and default models."),
                        )
                        .child(seg_strip(theme).children(
                            ProviderPresetFilter::ALL.into_iter().map(|f| {
                                seg_btn(
                                    format!("preset-filter-{}", f.label()),
                                    f.label(),
                                    current_filter == f,
                                    theme,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.provider_preset_filter = f;
                                        cx.notify();
                                    }),
                                )
                            }),
                        )),
                )
                .child(preset_grid)
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .when(mode == ProviderAddMode::Preset && self.provider_preset_selected, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .id("add-preset-back-btn")
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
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
                                        cx.listener(|this, _, _, cx| {
                                            this.provider_preset_selected = false;
                                            this.fetch_models_error = None;
                                            cx.notify();
                                        }),
                                    )
                                    .child(icon(Icon::ArrowLeft, 12.0, theme.text_muted))
                                    .child("Change preset"),
                            )
                            .when_some(preset_title, |el2, name| {
                                el2.child(badge(name, theme.accent_surface, theme.accent))
                            }),
                    )
                })
                .child(self.render_provider_inline_editor(false, cx))
                .into_any_element()
        };

        div()
            .rounded_xl()
            .bg(rgb(theme.surface_raised))
            .border_1()
            .border_color(rgb(theme.border_strong))
            .p_4()
            .flex()
            .flex_col()
            .gap_3p5()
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
                                    .child(format!("Add Provider on {target_name}")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                seg_strip(theme)
                                    .child(
                                        seg_btn(
                                            "add-mode-preset",
                                            "Preset",
                                            mode == ProviderAddMode::Preset,
                                            theme,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, w, cx| {
                                                this.set_provider_add_mode(
                                                    ProviderAddMode::Preset,
                                                    w,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    )
                                    .child(
                                        seg_btn(
                                            "add-mode-custom",
                                            "Custom API / ACP",
                                            mode == ProviderAddMode::Custom,
                                            theme,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, w, cx| {
                                                this.set_provider_add_mode(
                                                    ProviderAddMode::Custom,
                                                    w,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                icon_btn_hover("inline-add-prov-close", 24.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.collapse_provider_editors(cx)
                                        }),
                                    )
                                    .child(icon(Icon::X, 13.0, theme.text_muted)),
                            ),
                    ),
            )
            .child(body)
    }

    fn render_provider_inline_editor(
        &self,
        is_edit: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let connected_count = self.connected_env_ids().len();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let fetching = self.fetching_provider_models;
        let primary_btn_bg = if theme.is_dark { 0xf4f4f5 } else { 0x18181b };
        let primary_btn_hover = if theme.is_dark { 0xe4e4e7 } else { 0x27272a };
        let primary_btn_fg = if theme.is_dark { 0x09090b } else { 0xffffff };

        let field_label = |text: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.text_secondary))
                .child(text)
        };

        let is_acp = self.editing_provider_protocol.is_acp();
        let default_proto_compact = self.editing_provider_protocol.compact_label();
        let mut model_rows = div().flex().flex_col().gap_1p5();
        for (idx, row) in self.provider_model_inputs.iter().enumerate() {
            let override_proto = (!is_acp)
                .then_some(row.protocol_override)
                .flatten()
                .filter(|p| !p.is_acp() && *p != self.editing_provider_protocol);
            let picker_open = !is_acp && self.open_model_protocol_row == Some(idx);
            let pill_label = match override_proto {
                Some(p) => p.compact_label(),
                None => "Default",
            };
            model_rows = model_rows.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(div().flex_1().min_w_0().child(row.input.clone()))
                            .when(!is_acp, |el| {
                                el.child(
                                    div()
                                        .id(SharedString::from(format!("model-proto-btn-{idx}")))
                                        .flex_shrink_0()
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if override_proto.is_some() {
                                            rgb(theme.accent_surface)
                                        } else if picker_open {
                                            rgb(theme.row_active)
                                        } else {
                                            rgb(theme.surface)
                                        })
                                        .border_1()
                                        .border_color(if override_proto.is_some() {
                                            rgb(theme.accent)
                                        } else if picker_open {
                                            rgb(theme.border_strong)
                                        } else {
                                            rgb(theme.border)
                                        })
                                        .hover(move |s| {
                                            s.bg(if override_proto.is_some() {
                                                rgb(theme.accent_surface)
                                            } else {
                                                rgb(theme.row_hover)
                                            })
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_size(px(11.0))
                                        .font_weight(if override_proto.is_some() {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if override_proto.is_some() {
                                            rgb(theme.accent)
                                        } else {
                                            rgb(theme.text_muted)
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.toggle_model_protocol_picker(idx, cx);
                                            }),
                                        )
                                        .child(pill_label)
                                        .child(if picker_open {
                                            icon_rotated(
                                                Icon::ChevronDown,
                                                10.5,
                                                if override_proto.is_some() {
                                                    theme.accent
                                                } else {
                                                    theme.text_faint
                                                },
                                                std::f32::consts::PI,
                                            )
                                        } else {
                                            icon(
                                                Icon::ChevronDown,
                                                10.5,
                                                if override_proto.is_some() {
                                                    theme.accent
                                                } else {
                                                    theme.text_faint
                                                },
                                            )
                                        }),
                                )
                            })
                            .child(
                                icon_btn_hover(
                                    format!("remove-model-row-{idx}"),
                                    28.0,
                                    theme.error_surface,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.remove_provider_model_row(idx, cx);
                                    }),
                                )
                                .child(icon(Icon::Trash, 12.5, theme.text_muted)),
                            ),
                    )
                    .when(picker_open, |el| {
                        let choices: [(Option<ProviderProtocol>, SharedString); 4] = [
                            (
                                None,
                                SharedString::from(format!("Default ({default_proto_compact})")),
                            ),
                            (
                                Some(ProviderProtocol::OpenAiCompatible),
                                SharedString::from("Chat"),
                            ),
                            (
                                Some(ProviderProtocol::OpenAiResponses),
                                SharedString::from("Responses"),
                            ),
                            (
                                Some(ProviderProtocol::Anthropic),
                                SharedString::from("Anthropic"),
                            ),
                        ];
                        el.child(
                            div()
                                .px_2()
                                .py_1p5()
                                .rounded_lg()
                                .bg(rgb(theme.surface))
                                .border_1()
                                .border_color(rgb(theme.border))
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.text_faint))
                                        .mr_1()
                                        .child("Wire API:"),
                                )
                                .children(choices.into_iter().enumerate().map(|(c_idx, (opt, lbl))| {
                                    let selected = override_proto == opt;
                                    div()
                                        .id(SharedString::from(format!(
                                            "model-proto-opt-{idx}-{c_idx}"
                                        )))
                                        .px_2()
                                        .py_0p5()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if selected {
                                            if opt.is_some() {
                                                rgb(theme.accent_surface)
                                            } else {
                                                rgb(theme.row_active)
                                            }
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .border_1()
                                        .border_color(if selected {
                                            if opt.is_some() {
                                                rgb(theme.accent)
                                            } else {
                                                rgb(theme.border_strong)
                                            }
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .hover(move |s| {
                                            s.bg(if selected {
                                                if opt.is_some() {
                                                    rgb(theme.accent_surface)
                                                } else {
                                                    rgb(theme.row_active)
                                                }
                                            } else {
                                                rgb(theme.row_hover)
                                            })
                                        })
                                        .text_size(px(11.0))
                                        .font_weight(if selected {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if selected {
                                            if opt.is_some() {
                                                rgb(theme.accent)
                                            } else {
                                                rgb(theme.text)
                                            }
                                        } else {
                                            rgb(theme.text_secondary)
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.set_provider_model_protocol(idx, opt, cx);
                                            }),
                                        )
                                        .child(lbl)
                                })),
                        )
                    }),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_3p5()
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
                            .child(field_label(if is_acp {
                                "Protocol"
                            } else {
                                "Default Protocol"
                            }))
                            .when(!is_acp, |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.text_faint))
                                        .child("Can be overridden per model below"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1p5()
                            .children(ProviderProtocol::ALL.into_iter().map(|proto| {
                                let selected = self.editing_provider_protocol == proto;
                                div()
                                    .id(SharedString::from(format!(
                                        "set-proto-{}",
                                        proto.short_label()
                                    )))
                                    .flex_1()
                                    .px_2()
                                    .py_1p5()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(if selected {
                                        rgb(theme.row_active)
                                    } else {
                                        rgb(theme.surface)
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        rgb(theme.border_strong)
                                    } else {
                                        rgb(theme.border)
                                    })
                                    .hover(move |s| {
                                        s.bg(if selected {
                                            rgb(theme.row_active)
                                        } else {
                                            rgb(theme.row_hover)
                                        })
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(if selected {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if selected {
                                        rgb(theme.text)
                                    } else {
                                        rgb(theme.text_muted)
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.set_editing_provider_protocol(proto, cx)
                                        }),
                                    )
                                    .child(proto.short_label())
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(theme.text_muted))
                            .child(self.editing_provider_protocol.description()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(field_label("Provider Name"))
                    .child(self.provider_name_input.clone()),
            )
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
                                .child(field_label("ACP Command"))
                                .child(self.acp_command_input.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(field_label("Arguments (optional)"))
                                .child(self.acp_args_input.clone()),
                        ),
                )
            })
            .when(!self.editing_provider_protocol.is_acp(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(field_label("Base URL"))
                        .child(self.base_url_input.clone()),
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
                                .child(field_label("API Key"))
                                .when(is_edit && self.editing_provider_has_key, |el2| {
                                    el2.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .text_size(px(11.0))
                                            .text_color(rgb(theme.success))
                                            .child(icon(Icon::Check, 11.0, theme.success))
                                            .child("Key saved · leave blank to keep"),
                                    )
                                }),
                        )
                        .child(self.api_key_input.clone()),
                )
            })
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
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(field_label(
                                        if self.editing_provider_protocol.is_acp() {
                                            "Models / Modes"
                                        } else {
                                            "Models"
                                        },
                                    ))
                                    .child(badge(
                                        self.provider_model_inputs.len().to_string(),
                                        theme.surface,
                                        theme.text_muted,
                                    )),
                            )
                            .child(
                                div()
                                    .id("fetch-provider-models-btn")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(theme.surface))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(if fetching {
                                        rgb(theme.accent)
                                    } else {
                                        rgb(theme.text_secondary)
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.fetch_provider_models_for_form(cx)
                                        }),
                                    )
                                    .child(if fetching {
                                        icon_rotated(Icon::Loader, 11.5, theme.accent, spin_rad)
                                    } else {
                                        icon(Icon::RefreshCw, 11.5, theme.text_muted)
                                    })
                                    .child(if fetching {
                                        if self.editing_provider_protocol.is_acp() {
                                            "Probing ACP…"
                                        } else {
                                            "Fetching models…"
                                        }
                                    } else if self.editing_provider_protocol.is_acp() {
                                        "Probe ACP models"
                                    } else {
                                        "Fetch available models"
                                    }),
                            ),
                    )
                    .when(self.provider_model_inputs.is_empty(), |el| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(rgb(theme.surface))
                                .border_1()
                                .border_color(rgb(theme.border_subtle))
                                .text_xs()
                                .text_color(rgb(theme.text_muted))
                                .child("No models added yet. Add a model manually or fetch available models from the endpoint."),
                        )
                    })
                    .when(!self.provider_model_inputs.is_empty(), |el| {
                        el.child(model_rows)
                    })
                    .child(
                        div()
                            .id("add-model-row-btn")
                            .w_full()
                            .py_1p5()
                            .rounded_lg()
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .text_xs()
                            .text_color(rgb(theme.text_secondary))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, w, cx| this.add_provider_model_row(w, cx)),
                            )
                            .child(icon(Icon::Plus, 12.0, theme.text_muted))
                            .child("Add model"),
                    )
                    .when_some(self.fetch_models_error.clone(), |el, err| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.error))
                                .child(err),
                        )
                    }),
            )
            .when(!self.editing_provider_protocol.is_acp(), |el| {
                el.child(
                    div()
                        .pt_2p5()
                        .border_t_1()
                        .border_color(rgb(theme.border_subtle))
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(field_label("Token Limits (optional)"))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.text_faint))
                                        .child("Leave blank to auto-detect"),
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
                                                .text_size(px(11.0))
                                                .text_color(rgb(theme.text_muted))
                                                .child("Context Window"),
                                        )
                                        .child(self.context_window_input.clone()),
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
                                                .text_size(px(11.0))
                                                .text_color(rgb(theme.text_muted))
                                                .child("Max Output Tokens"),
                                        )
                                        .child(self.max_output_tokens_input.clone()),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .pt_2p5()
                    .border_t_1()
                    .border_color(rgb(theme.border_subtle))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(if is_edit {
                        let status_el = match &self.provider_autosave_state {
                            ProviderAutosaveState::Saving => div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(theme.text_muted))
                                .child(icon_rotated(Icon::Loader, 12.0, theme.text_muted, spin_rad))
                                .child("Saving…"),
                            ProviderAutosaveState::Saved => div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(theme.success))
                                .child(icon(Icon::Check, 12.0, theme.success))
                                .child("Saved automatically"),
                            ProviderAutosaveState::Error(err) => div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(theme.error))
                                .child(icon(Icon::AlertTriangle, 12.0, theme.error))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .child(err.clone()),
                                ),
                            ProviderAutosaveState::Idle => div()
                                .text_xs()
                                .text_color(rgb(theme.text_faint))
                                .child("Changes save automatically"),
                        };
                        status_el.into_any_element()
                    } else {
                        div()
                            .id("prov-form-cancel")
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
                                cx.listener(|this, _, _, cx| this.collapse_provider_editors(cx)),
                            )
                            .child("Cancel")
                            .into_any_element()
                    })
                    .child(
                        div()
                            .flex_shrink_0()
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
                                        .bg(rgb(theme.surface))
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
                                                this.push_provider_form_to_all_connected(w, cx)
                                            }),
                                        )
                                        .child(format!("Sync All ({connected_count})")),
                                )
                            })
                            .child(if is_edit {
                                div()
                                    .id("models-done-btn")
                                    .flex_shrink_0()
                                    .px_3()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(rgb(theme.surface))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.collapse_provider_editors(cx)
                                        }),
                                    )
                                    .child("Done")
                                    .into_any_element()
                            } else {
                                div()
                                    .id("models-save-btn")
                                    .flex_shrink_0()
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
                                        cx.listener(|this, _, w, cx| {
                                            this.save_provider_form(true, w, cx)
                                        }),
                                    )
                                    .child("Add provider")
                                    .into_any_element()
                            }),
                    ),
            )
    }

    /// Searchable checkbox picker modal for importing models discovered via `Fetch available models`
    /// / `Probe ACP` (modeled after `dsh`'s `ModelListEditor` picker modal).
    pub(super) fn render_fetch_models_modal_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let primary_btn_bg = if theme.is_dark { 0xf4f4f5 } else { 0x18181b };
        let primary_btn_hover = if theme.is_dark { 0xe4e4e7 } else { 0x27272a };
        let primary_btn_fg = if theme.is_dark { 0x09090b } else { 0xffffff };

        let visible = self.filtered_fetch_model_candidates();
        let total = self.fetch_models_candidates.len();
        let picked_count = self.fetch_models_picked.len();
        let all_visible_picked = !visible.is_empty()
            && visible
                .iter()
                .all(|m| self.fetch_models_picked.contains(m));
        let existing_set: HashSet<String> = self.current_form_models(cx).into_iter().collect();
        let has_query = !self.fetch_models_search_query.trim().is_empty();
        let max_list_h = (self.window_height_px - 320.0).clamp(180.0, 360.0);

        let provider_label = {
            let name = self.provider_name_input.read(cx).text().trim().to_string();
            if name.is_empty() {
                "this provider".to_string()
            } else {
                name
            }
        };

        let mut list = div().w_full().flex().flex_col().gap_0p5();
        if visible.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_6()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("No matching models."),
            );
        } else {
            for (idx, model_id) in visible.iter().enumerate() {
                let checked = self.fetch_models_picked.contains(model_id);
                let already_added = existing_set.contains(model_id);
                let m_toggle = model_id.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("fetch-cand-{idx}")))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_lg()
                        .cursor_pointer()
                        .bg(if checked {
                            rgb(theme.row_active)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(move |s| {
                            s.bg(if checked {
                                rgb(theme.row_active)
                            } else {
                                rgb(theme.row_hover)
                            })
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2p5()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.toggle_fetch_model_candidate(m_toggle.clone(), cx);
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2p5()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .size(px(15.0))
                                        .rounded(px(4.0))
                                        .bg(if checked {
                                            rgb(theme.accent)
                                        } else {
                                            rgb(theme.surface)
                                        })
                                        .border_1()
                                        .border_color(if checked {
                                            rgb(theme.accent)
                                        } else {
                                            rgb(theme.border_strong)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(checked, |el| {
                                            el.child(icon(Icon::Check, 10.5, 0xffffff))
                                        }),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(if checked {
                                            rgb(theme.text)
                                        } else {
                                            rgb(theme.text_secondary)
                                        })
                                        .child(model_id.clone()),
                                ),
                        )
                        .when(already_added, |el| {
                            el.child(badge("Added", theme.surface_raised, theme.text_muted))
                        }),
                );
            }
        }

        div()
            .id("fetch-models-backdrop")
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
                    this.close_fetch_models_modal(cx);
                }),
            )
            .child(
                div()
                    .id("fetch-models-panel")
                    .w(px(500.0))
                    .max_w_full()
                    .rounded_2xl()
                    .overflow_hidden()
                    .bg(rgb(theme.canvas))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_2xl()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_5()
                            .pt_4()
                            .pb_3()
                            .border_b_1()
                            .border_color(rgb(theme.border_subtle))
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
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme.text))
                                            .child("Choose models to add"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(theme.text_muted))
                                            .child(format!(
                                                "Found {total} model{} from {provider_label}. Select the ones to import.",
                                                if total == 1 { "" } else { "s" }
                                            )),
                                    ),
                            )
                            .child(
                                icon_btn_hover("fetch-models-close", 24.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.close_fetch_models_modal(cx)
                                        }),
                                    )
                                    .child(icon(Icon::X, 13.5, theme.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_5()
                            .py_3()
                            .border_b_1()
                            .border_color(rgb(theme.border_subtle))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_lg()
                                    .bg(rgb(theme.surface))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(icon(Icon::Search, 13.0, theme.text_muted))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(self.fetch_models_search_input.clone()),
                                    )
                                    .when(has_query, |el| {
                                        el.child(
                                            icon_btn_hover(
                                                "fetch-models-clear-q",
                                                18.0,
                                                theme.row_hover,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, w, cx| {
                                                    this.fetch_models_search_query.clear();
                                                    this.fetch_models_search_input.update(
                                                        cx,
                                                        |i, cx| i.clear(w, cx),
                                                    );
                                                    cx.notify();
                                                }),
                                            )
                                            .child(icon(Icon::X, 11.0, theme.text_muted)),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .id("fetch-models-toggle-all")
                                    .flex_shrink_0()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(rgb(theme.surface))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(theme.text_secondary))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.toggle_select_all_visible_fetch_models(cx)
                                        }),
                                    )
                                    .child(if all_visible_picked {
                                        "Deselect all"
                                    } else {
                                        "Select all"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("fetch-models-list-scroll")
                            .w_full()
                            .max_h(px(max_list_h))
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_3()
                            .py_2()
                            .child(list),
                    )
                    .when(!self.editing_provider_protocol.is_acp(), |el| {
                        let def_compact = self.editing_provider_protocol.compact_label();
                        let import_proto = self.fetch_models_import_protocol.filter(|p| {
                            !p.is_acp() && *p != self.editing_provider_protocol
                        });
                        let import_choices: [(Option<ProviderProtocol>, SharedString); 4] = [
                            (
                                None,
                                SharedString::from(format!("Default ({def_compact})")),
                            ),
                            (
                                Some(ProviderProtocol::OpenAiCompatible),
                                SharedString::from("Chat"),
                            ),
                            (
                                Some(ProviderProtocol::OpenAiResponses),
                                SharedString::from("Responses"),
                            ),
                            (
                                Some(ProviderProtocol::Anthropic),
                                SharedString::from("Anthropic"),
                            ),
                        ];
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px_5()
                                .py_2()
                                .border_t_1()
                                .border_color(rgb(theme.border_subtle))
                                .bg(rgb(theme.canvas))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .child("Import as"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .children(import_choices.into_iter().enumerate().map(
                                            |(c_idx, (opt, lbl))| {
                                                let selected = import_proto == opt;
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "fetch-import-proto-{c_idx}"
                                                    )))
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_md()
                                                    .cursor_pointer()
                                                    .bg(if selected {
                                                        if opt.is_some() {
                                                            rgb(theme.accent_surface)
                                                        } else {
                                                            rgb(theme.row_active)
                                                        }
                                                    } else {
                                                        rgb(theme.surface)
                                                    })
                                                    .border_1()
                                                    .border_color(if selected {
                                                        if opt.is_some() {
                                                            rgb(theme.accent)
                                                        } else {
                                                            rgb(theme.border_strong)
                                                        }
                                                    } else {
                                                        rgb(theme.border)
                                                    })
                                                    .hover(move |s| {
                                                        s.bg(if selected {
                                                            if opt.is_some() {
                                                                rgb(theme.accent_surface)
                                                            } else {
                                                                rgb(theme.row_active)
                                                            }
                                                        } else {
                                                            rgb(theme.row_hover)
                                                        })
                                                    })
                                                    .text_size(px(11.0))
                                                    .font_weight(if selected {
                                                        FontWeight::MEDIUM
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(if selected {
                                                        if opt.is_some() {
                                                            rgb(theme.accent)
                                                        } else {
                                                            rgb(theme.text)
                                                        }
                                                    } else {
                                                        rgb(theme.text_secondary)
                                                    })
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.fetch_models_import_protocol = opt;
                                                            cx.notify();
                                                        }),
                                                    )
                                                    .child(lbl)
                                            },
                                        )),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(rgb(theme.border_subtle))
                            .bg(rgb(theme.surface))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .child(format!(
                                        "{picked_count} selected · {} of {total}",
                                        visible.len()
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("fetch-models-cancel")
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
                                                cx.listener(|this, _, _, cx| {
                                                    this.close_fetch_models_modal(cx)
                                                }),
                                            )
                                            .child("Cancel"),
                                    )
                                    .child(
                                        div()
                                            .id("fetch-models-adopt")
                                            .px_3p5()
                                            .py_1p5()
                                            .rounded_lg()
                                            .bg(if picked_count > 0 {
                                                rgb(primary_btn_bg)
                                            } else {
                                                rgb(theme.surface_raised)
                                            })
                                            .hover(move |s| {
                                                if picked_count > 0 {
                                                    s.bg(rgb(primary_btn_hover))
                                                } else {
                                                    s
                                                }
                                            })
                                            .cursor_pointer()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if picked_count > 0 {
                                                rgb(primary_btn_fg)
                                            } else {
                                                rgb(theme.text_faint)
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if picked_count > 0 {
                                                        this.adopt_picked_fetched_models(cx);
                                                    }
                                                }),
                                            )
                                            .child(if picked_count > 0 {
                                                format!("Add selected ({picked_count})")
                                            } else {
                                                "Add selected".to_string()
                                            }),
                                    ),
                            ),
                    ),
            )
    }
}

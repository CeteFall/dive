use super::helpers::*;
use super::ui_kit::{divider, icon_btn_hover, menu_row, popover_card, section_heading};
use super::*;
use crate::composer_triggers::{ActiveTrigger, TriggerKind};
use crate::icons::{Icon, icon};
use crate::selectable_text::FileIconKind;
use dive_proto::{ReasoningEffort, SandboxMode, ThreadId};
use gpui::{
    Bounds, ClipboardItem, Context, Corners, Edges, FontWeight, Image, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, PaintQuad, SharedString, anchored, canvas, div, img,
    point, prelude::*, px, rgb, rgba, size, svg,
};
use std::sync::Arc;

impl DiveApp {
    pub(super) fn render_thread_menu_overlay(
        &self,
        thread_id: ThreadId,
        x_px: f32,
        y_px: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let summary = self.threads.iter().find(|t| t.id == thread_id);
        let pinned = summary.is_some_and(|t| t.pinned);
        let archived = summary.is_some_and(|t| t.archived);
        let snoozed = summary.is_some_and(|t| t.is_snoozed(chrono::Utc::now()));
        let shared = summary.is_some_and(|t| t.shared_in_ocean);
        let managed_wt = summary.is_some_and(|t| t.managed_worktree);
        let wt_path_copy = summary.and_then(|t| t.worktree.clone());
        let unread = !archived && !snoozed && self.unread_threads.contains(&thread_id);
        let title_preview = summary.map_or_else(|| "Session".into(), |t| t.title.clone());

        let max_menu_h = (self.window_height_px - 24.0).max(120.0);
        let menu_items = div()
            .id("thread-action-popover-scroll")
            .max_h(px(max_menu_h))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .px_2p5()
                    .py_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.text_muted))
                    .child(title_preview),
            )
            .child(divider(theme))
            .child(
                menu_row(
                    "menu-generate-title",
                    Icon::Sparkles,
                    "Generate title",
                    false,
                    theme,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| this.generate_thread_title(thread_id, cx)),
                ),
            )
            .child(
                menu_row("menu-rename", Icon::Pencil, "Rename", false, theme).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, w, cx| this.begin_rename(thread_id, w, cx)),
                ),
            )
            .child(
                menu_row(
                    "menu-pin",
                    Icon::Pin,
                    if pinned { "Unpin" } else { "Pin" },
                    false,
                    theme,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_pin_thread(thread_id, !pinned, cx)
                    }),
                ),
            )
            .when(!archived, |el| {
                el.child(
                    menu_row(
                        "menu-unread",
                        Icon::Eye,
                        if unread {
                            "Mark as read"
                        } else {
                            "Mark as unread"
                        },
                        false,
                        theme,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_unread_thread(thread_id, !unread, cx)
                        }),
                    ),
                )
            })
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
                    theme,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_share_thread(thread_id, !shared, cx)
                    }),
                ),
            )
            .child(divider(theme))
            .child(
                menu_row("menu-duplicate", Icon::Copy, "Duplicate", false, theme).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| this.duplicate_thread(thread_id, cx)),
                ),
            )
            .child(
                menu_row("menu-copy-id", Icon::Copy, "Copy ID", false, theme).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.thread_menu = None;
                        cx.write_to_clipboard(ClipboardItem::new_string(thread_id.0.to_string()));
                        this.show_toast("Copied thread ID to clipboard.", false, cx);
                    }),
                ),
            )
            .when_some(wt_path_copy, |el, wt_p| {
                el.child(
                    menu_row(
                        "menu-copy-worktree",
                        Icon::GitBranch,
                        "Copy worktree path",
                        false,
                        theme,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.thread_menu = None;
                            cx.write_to_clipboard(ClipboardItem::new_string(wt_p.clone()));
                            this.show_toast("Copied worktree path to clipboard.", false, cx);
                        }),
                    ),
                )
            })
            .when(!archived, |el| {
                el.child(
                    menu_row(
                        "menu-snooze",
                        Icon::Clock,
                        if snoozed { "Unsnooze" } else { "Snooze…" },
                        false,
                        theme,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            if snoozed {
                                this.snooze_thread(thread_id, None, cx);
                            } else {
                                this.open_snooze_menu(
                                    thread_id,
                                    ev.position.x.into(),
                                    ev.position.y.into(),
                                    cx,
                                );
                            }
                        }),
                    ),
                )
            })
            .child(
                menu_row(
                    "menu-archive",
                    if archived {
                        Icon::RotateCcw
                    } else {
                        Icon::Check
                    },
                    if archived { "Un-settle" } else { "Settle" },
                    false,
                    theme,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_archive_thread(thread_id, !archived, cx)
                    }),
                ),
            )
            .child(divider(theme))
            .when(managed_wt, |el| {
                el.child(
                    menu_row(
                        "menu-delete-wt",
                        Icon::Trash,
                        "Delete + remove worktree",
                        true,
                        theme,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.delete_thread_with_worktree(thread_id, true, cx)
                        }),
                    ),
                )
            })
            .child(
                menu_row(
                    "menu-delete",
                    Icon::Trash,
                    if managed_wt {
                        "Delete (keep worktree)"
                    } else {
                        "Delete"
                    },
                    true,
                    theme,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| this.delete_thread(thread_id, cx)),
                ),
            );

        let menu_card = popover_card("thread-action-popover", 220.0, theme)
            .p_1p5()
            .child(menu_items);

        let menu_p = anim_progress(self.menu_opened_at, 115.0);
        let positioned = anchored()
            .position(point(px(x_px), px(y_px)))
            .child(div().p(px(8.0)).opacity(menu_p).child(menu_card));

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
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.thread_menu = None;
                    this.menu_opened_at = None;
                    cx.notify();
                }),
            )
            .child(positioned)
    }

    pub(super) fn render_snooze_menu_overlay(
        &self,
        thread_id: ThreadId,
        x_px: f32,
        y_px: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let now_local = chrono::Local::now();
        let now_utc = chrono::Utc::now();
        let is_snoozed = self
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .is_some_and(|t| t.is_snoozed(now_utc));

        let mut items = div().flex().flex_col().gap_0p5().child(
            div()
                .px_2p5()
                .py_1()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(icon(Icon::Clock, 11.5, theme.text_faint))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.text_muted))
                        .child("Snooze until"),
                ),
        );

        if is_snoozed {
            items = items
                .child(divider(theme))
                .child(
                    menu_row("snooze-wake-now", Icon::RotateCcw, "Wake up now", false, theme)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.snooze_thread(thread_id, None, cx)
                            }),
                        ),
                );
        }

        items = items.child(divider(theme));
        for preset in SnoozePreset::ALL {
            let until = preset.target_utc(now_local);
            let sub = preset.subtitle(now_local);
            items = items.child(
                div()
                    .id(SharedString::from(format!("snooze-preset-{}", preset.label())))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.snooze_thread(thread_id, Some(until), cx)
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::Clock, 12.5, theme.text_muted))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_secondary))
                                    .child(preset.label()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_faint))
                            .child(sub),
                    ),
            );
        }

        let pop_p = anim_progress(self.snooze_menu_opened_at, 115.0);
        let clamped_x = x_px.min((self.window_width_px - 248.0).max(12.0));
        let clamped_y = y_px.min((self.window_height_px - 220.0).max(12.0));

        div()
            .id("snooze-menu-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.snooze_menu = None;
                    this.snooze_menu_opened_at = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.snooze_menu = None;
                    this.snooze_menu_opened_at = None;
                    cx.notify();
                }),
            )
            .child(
                anchored()
                    .position(point(px(clamped_x), px(clamped_y)))
                    .child(
                        popover_card("snooze-action-popover", 228.0, theme)
                            .p_1p5()
                            .opacity(pop_p)
                            .mt(px((1.0 - pop_p) * 4.0))
                            .child(items),
                    ),
            )
    }

    pub(super) fn render_composer_popover_overlay(
        &self,
        popover: ComposerPopover,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card = match popover {
            ComposerPopover::ProviderModel => {
                self.render_provider_model_card(cx).into_any_element()
            }
            ComposerPopover::Sandbox => self.render_sandbox_card(cx).into_any_element(),
            ComposerPopover::Worktree => self.render_worktree_card(cx).into_any_element(),
        };

        let align_right = popover == ComposerPopover::ProviderModel;
        let pop_p = anim_progress(self.popover_opened_at, 115.0);
        let term_offset = if self.terminal_open {
            self.terminal_height_px
        } else {
            0.0
        };
        let img_offset = if !self.pending_images.is_empty() {
            64.0
        } else if !self.pending_files.is_empty() {
            48.0
        } else {
            0.0
        };
        let pop_pb = 102.0 + term_offset + img_offset + pop_p * 8.0;

        div()
            .id("composer-popover-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .flex_row()
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.effort_slider_dragging {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        this.set_effort_from_slider_x(ev.position.x.into(), cx);
                    } else {
                        this.effort_slider_dragging = false;
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _, _| {
                    this.effort_slider_dragging = false;
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    cx.stop_propagation();
                    this.effort_slider_dragging = false;
                    this.composer_popover = None;
                    this.popover_opened_at = None;
                    this.focus_prompt(w, cx);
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

    fn render_provider_model_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let active_pid = self.runtime_settings.active_provider_id.clone();
        let active_model = self.runtime_settings.active_model.clone();
        let searching = !self.model_search_query.trim().is_empty();
        let fav_count = self.favorite_model_count();
        let total_models: usize = self
            .runtime_settings
            .providers
            .iter()
            .map(|p| p.models.len())
            .sum();

        // Left column: Favorites + All + configured Providers (highlight-only, no checkmarks).
        let is_fav_tab = !searching && matches!(self.model_picker_tab, ModelPickerTab::Favorites);
        let is_all_tab = searching || matches!(self.model_picker_tab, ModelPickerTab::All);

        let mut left_list = div()
            .id("model-picker-prov-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_1p5()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .id("mp-tab-favorites")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if is_fav_tab {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            this.model_picker_tab = ModelPickerTab::Favorites;
                            this.model_picker_idx = 0;
                            if !this.model_search_query.is_empty() {
                                this.model_search_query.clear();
                                this.model_search_input
                                    .update(cx, |i, cx| i.set_text("", w, cx));
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .min_w_0()
                            .gap_2()
                            .child(icon(
                                if fav_count > 0 {
                                    Icon::StarFilled
                                } else {
                                    Icon::Star
                                },
                                11.5,
                                if fav_count > 0 {
                                    theme.warning
                                } else {
                                    theme.text_faint
                                },
                            ))
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(if is_fav_tab {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if is_fav_tab {
                                        rgb(theme.text)
                                    } else {
                                        rgb(theme.text_secondary)
                                    })
                                    .child("Favorites"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_faint))
                            .child(format!("{fav_count}")),
                    ),
            )
            .child(
                div()
                    .id("mp-tab-all")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if is_all_tab {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            this.model_picker_tab = ModelPickerTab::All;
                            this.model_picker_idx = 0;
                            if !this.model_search_query.is_empty() {
                                this.model_search_query.clear();
                                this.model_search_input
                                    .update(cx, |i, cx| i.set_text("", w, cx));
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(if is_all_tab {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_all_tab {
                                rgb(theme.text)
                            } else {
                                rgb(theme.text_secondary)
                            })
                            .child("All Providers"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_faint))
                            .child(format!("{total_models}")),
                    ),
            )
            .child(div().my_1().mx_1().h(px(1.0)).bg(rgb(theme.border_subtle)));

        for p in &self.runtime_settings.providers {
            let sel = !searching && self.model_picker_tab == ModelPickerTab::Provider(p.id.clone());
            let local = provider_is_local_no_key(p);
            let pid = p.id.clone();
            let dot = if p.has_api_key {
                theme.success
            } else if local {
                theme.accent
            } else {
                theme.text_faint
            };
            left_list = left_list.child(
                div()
                    .id(SharedString::from(format!("pop-prov-{}", p.id)))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if sel {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, w, cx| {
                            this.model_picker_tab = ModelPickerTab::Provider(pid.clone());
                            this.model_picker_idx = 0;
                            if !this.model_search_query.is_empty() {
                                this.model_search_query.clear();
                                this.model_search_input
                                    .update(cx, |i, cx| i.set_text("", w, cx));
                            }
                            cx.notify();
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
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(rgb(dot)),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(if sel {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if sel {
                                        rgb(theme.text)
                                    } else {
                                        rgb(theme.text_secondary)
                                    })
                                    .child(p.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_faint))
                            .child(format!("{}", p.models.len())),
                    ),
            );
        }

        // Right column: searchable model list (highlight-only, clean fixed right slot for Star, no checkmarks).
        let models = self.filtered_picker_models();
        let show_prov_name =
            searching || !matches!(self.model_picker_tab, ModelPickerTab::Provider(_));
        let mut model_list = div()
            .id("model-picker-models-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_1p5()
            .flex()
            .flex_col()
            .gap_0p5();

        if models.is_empty() {
            let empty_msg = if searching {
                "No matching models"
            } else if matches!(self.model_picker_tab, ModelPickerTab::Favorites) {
                "Star any model to pin it here"
            } else {
                "No models configured"
            };
            model_list = model_list.child(
                div()
                    .px_3()
                    .py_6()
                    .flex()
                    .justify_center()
                    .text_xs()
                    .text_color(rgb(theme.text_faint))
                    .child(empty_msg),
            );
        } else {
            for (idx, (pid, pname, model)) in models.into_iter().enumerate() {
                let is_active = pid == active_pid && model == active_model;
                let is_kb_focus = searching && idx == self.model_picker_idx;
                let is_fav = self.appearance.is_favorite_model(&pid, &model);
                let (pid_pick, model_pick) = (pid.clone(), model.clone());
                let (pid_fav, model_fav) = (pid.clone(), model.clone());

                model_list = model_list.child(
                    div()
                        .id(SharedString::from(format!("pop-model-{idx}-{pid}-{model}")))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if is_active {
                            rgb(theme.row_active)
                        } else if is_kb_focus {
                            rgb(theme.row_hover)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, w, cx| {
                                this.select_provider(
                                    pid_pick.clone(),
                                    Some(model_pick.clone()),
                                    true,
                                    cx,
                                );
                                this.focus_prompt(w, cx);
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .font_weight(if is_active {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if is_active {
                                    rgb(theme.text)
                                } else {
                                    rgb(theme.text_secondary)
                                })
                                .child(model),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .when(show_prov_name, |el| {
                                    el.child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(theme.text_faint))
                                            .child(pname),
                                    )
                                })
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pop-fav-{idx}-{pid}")))
                                        .size(px(20.0))
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(rgb(theme.row_active)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .opacity(if is_fav { 1.0 } else { 0.35 })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_favorite_model(
                                                    pid_fav.clone(),
                                                    model_fav.clone(),
                                                    cx,
                                                );
                                            }),
                                        )
                                        .child(icon(
                                            if is_fav { Icon::StarFilled } else { Icon::Star },
                                            11.5,
                                            if is_fav {
                                                theme.warning
                                            } else {
                                                theme.text_muted
                                            },
                                        )),
                                ),
                        ),
                );
            }
        }

        // Bottom full-width draggable Effort slider.
        let cur_eff = self.runtime_settings.reasoning_effort;
        let eff_idx = ReasoningEffort::ALL
            .iter()
            .position(|e| *e == cur_eff)
            .unwrap_or(2);
        let eff_ratio = eff_idx as f32 / (ReasoningEffort::ALL.len() - 1) as f32;
        let bounds_ref = self.effort_slider_bounds.clone();

        let slider_track = div()
            .id("effort-slider-track")
            .w_full()
            .h(px(22.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.effort_slider_dragging = true;
                    this.set_effort_from_slider_x(ev.position.x.into(), cx);
                }),
            )
            .child(
                canvas(
                    move |bounds, _window, _cx| {
                        let left: f32 = bounds.origin.x.into();
                        let width: f32 = bounds.size.width.into();
                        if let Ok(mut guard) = bounds_ref.lock() {
                            *guard = Some((left + 7.0, (width - 14.0).max(1.0)));
                        }
                        bounds
                    },
                    move |bounds, _, window, _cx| {
                        let pad = 7.0f32;
                        let left: f32 = f32::from(bounds.origin.x) + pad;
                        let width: f32 = (f32::from(bounds.size.width) - pad * 2.0).max(1.0);
                        let cy: f32 =
                            f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;
                        let track_h = 4.0f32;

                        // Base rail
                        window.paint_quad(PaintQuad {
                            bounds: Bounds {
                                origin: point(px(left), px(cy - track_h * 0.5)),
                                size: size(px(width), px(track_h)),
                            },
                            corner_radii: Corners::all(px(track_h * 0.5)),
                            background: rgb(theme.border_strong).into(),
                            border_widths: Edges::default(),
                            border_color: rgba(0x00000000).into(),
                            border_style: Default::default(),
                        });

                        // Filled progress
                        let fill_w = (width * eff_ratio).max(0.0);
                        if fill_w > 0.5 {
                            window.paint_quad(PaintQuad {
                                bounds: Bounds {
                                    origin: point(px(left), px(cy - track_h * 0.5)),
                                    size: size(px(fill_w), px(track_h)),
                                },
                                corner_radii: Corners::all(px(track_h * 0.5)),
                                background: rgb(theme.accent).into(),
                                border_widths: Edges::default(),
                                border_color: rgba(0x00000000).into(),
                                border_style: Default::default(),
                            });
                        }

                        // Subtle detent dots
                        for i in 0..ReasoningEffort::ALL.len() {
                            let rx =
                                left + width * (i as f32 / (ReasoningEffort::ALL.len() - 1) as f32);
                            let dot_r = 2.0f32;
                            window.paint_quad(PaintQuad {
                                bounds: Bounds {
                                    origin: point(px(rx - dot_r), px(cy - dot_r)),
                                    size: size(px(dot_r * 2.0), px(dot_r * 2.0)),
                                },
                                corner_radii: Corners::all(px(dot_r)),
                                background: rgb(if i <= eff_idx {
                                    theme.accent
                                } else {
                                    theme.text_faint
                                })
                                .into(),
                                border_widths: Edges::default(),
                                border_color: rgba(0x00000000).into(),
                                border_style: Default::default(),
                            });
                        }

                        // Circular thumb
                        let tx = left + width * eff_ratio;
                        let thumb_d = 14.0f32;
                        window.paint_quad(PaintQuad {
                            bounds: Bounds {
                                origin: point(px(tx - thumb_d * 0.5), px(cy - thumb_d * 0.5)),
                                size: size(px(thumb_d), px(thumb_d)),
                            },
                            corner_radii: Corners::all(px(thumb_d * 0.5)),
                            background: rgb(if eff_idx == 0 {
                                theme.text_muted
                            } else {
                                theme.accent
                            })
                            .into(),
                            border_widths: Edges::all(px(2.0)),
                            border_color: rgb(theme.surface_overlay).into(),
                            border_style: Default::default(),
                        });
                    },
                )
                .size_full(),
            );

        let tick_labels = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .children(ReasoningEffort::ALL.into_iter().map(|eff| {
                let sel = eff == cur_eff;
                let short = match eff {
                    ReasoningEffort::Medium => "Med",
                    other => other.label(),
                };
                div()
                    .id(SharedString::from(format!("effort-tick-{}", eff.label())))
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_size(px(10.5))
                    .font_weight(if sel {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if sel {
                        rgb(theme.text)
                    } else {
                        rgb(theme.text_faint)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.set_reasoning_effort(eff, false, cx);
                        }),
                    )
                    .child(short)
            }));

        let term_offset = if self.terminal_open {
            self.terminal_height_px
        } else {
            0.0
        };
        let body_h = (self.window_height_px - term_offset - 220.0).clamp(150.0, 276.0);

        div()
            .id("composer-popover-card")
            .w(px(520.0))
            .max_w_full()
            .rounded_xl()
            .overflow_hidden()
            .bg(rgb(theme.surface_overlay))
            .border_1()
            .border_color(rgb(theme.border_strong))
            .shadow_2xl()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .h(px(body_h))
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .w(px(164.0))
                            .flex_shrink_0()
                            .h_full()
                            .bg(rgb(theme.sidebar))
                            .border_r_1()
                            .border_color(rgb(theme.border_subtle))
                            .flex()
                            .flex_col()
                            .child(left_list)
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .p_1p5()
                                    .border_t_1()
                                    .border_color(rgb(theme.border_subtle))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id("pop-add-provider")
                                            .flex_1()
                                            .min_w_0()
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .text_xs()
                                            .text_color(rgb(theme.text_muted))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.composer_popover = None;
                                                    this.set_settings_open(
                                                        Some(SettingsTab::Providers),
                                                        cx,
                                                    );
                                                    this.open_inline_add_provider(cx);
                                                }),
                                            )
                                            .child(icon(Icon::Plus, 12.0, theme.text_muted))
                                            .child("Add provider"),
                                    )
                                    .child(
                                        icon_btn_hover(
                                            "pop-manage-providers",
                                            24.0,
                                            theme.row_hover,
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.composer_popover = None;
                                                this.set_settings_open(
                                                    Some(SettingsTab::Providers),
                                                    cx,
                                                );
                                            }),
                                        )
                                        .child(icon(
                                            Icon::Settings,
                                            12.5,
                                            theme.text_muted,
                                        )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_3()
                                    .py_2()
                                    .border_b_1()
                                    .border_color(rgb(theme.border_subtle))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(icon(Icon::Search, 13.0, theme.text_faint))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(self.model_search_input.clone()),
                                    )
                                    .when(searching, |el| {
                                        el.child(
                                            icon_btn_hover(
                                                "pop-model-search-clear",
                                                18.0,
                                                theme.row_hover,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, w, cx| {
                                                    this.model_search_query.clear();
                                                    this.model_picker_idx = 0;
                                                    this.model_search_input
                                                        .update(cx, |i, cx| i.set_text("", w, cx));
                                                    cx.notify();
                                                }),
                                            )
                                            .child(icon(Icon::X, 11.0, theme.text_muted)),
                                        )
                                    }),
                            )
                            .child(model_list),
                    ),
            )
            .child(
                div()
                    .px_4()
                    .py_2p5()
                    .bg(rgb(theme.surface))
                    .border_t_1()
                    .border_color(rgb(theme.border_subtle))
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
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text_muted))
                                    .child("Effort"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if cur_eff == ReasoningEffort::Off {
                                        rgb(theme.text_faint)
                                    } else {
                                        rgb(theme.text)
                                    })
                                    .child(cur_eff.label()),
                            ),
                    )
                    .child(slider_track)
                    .child(tick_labels),
            )
    }

    fn render_sandbox_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let current = self.runtime_settings.sandbox_mode;
        let rows = div()
            .flex()
            .flex_col()
            .gap_1()
            .children(SandboxMode::ALL.into_iter().map(|mode| {
                let sel = mode == current;
                let full = mode == SandboxMode::FullAccess;
                let (ic, dot) = match mode {
                    SandboxMode::ReadOnly => (Icon::Eye, theme.accent),
                    SandboxMode::WorktreeOnly => (Icon::Shield, theme.success),
                    SandboxMode::FullAccess => (Icon::AlertTriangle, theme.warning),
                };
                div()
                    .id(SharedString::from(format!("pop-sandbox-{}", mode.label())))
                    .w_full()
                    .px_2p5()
                    .py_2()
                    .rounded_lg()
                    .cursor_pointer()
                    .bg(if sel {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.set_sandbox_mode(mode, true, cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(icon(ic, 13.0, dot))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(if sel {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if full {
                                        rgb(theme.warning)
                                    } else {
                                        rgb(theme.text)
                                    })
                                    .child(mode.label()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(theme.text_muted))
                            .child(mode.description()),
                    )
            }));

        popover_card("composer-popover-card", 312.0, theme)
            .child(section_heading("SANDBOX MODE", theme))
            .child(rows)
    }

    fn render_worktree_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let snap = self.worktrees_snapshot.as_ref();
        let default_base = snap.and_then(|s| s.default_branch.clone());
        let current_target = &self.draft_worktree_target;
        let is_local = matches!(current_target, DraftWorktreeTarget::Local);
        let is_new_wt = matches!(current_target, DraftWorktreeTarget::NewWorktree { .. });
        let selected_base = match current_target {
            DraftWorktreeTarget::NewWorktree { base_ref } => base_ref.clone(),
            _ => None,
        };

        let mut card = popover_card("composer-worktree-card", 348.0, theme)
            .child(section_heading("WORKSPACE ISOLATION", theme))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .id("pop-wt-local")
                            .w_full()
                            .px_2p5()
                            .py_2()
                            .rounded_lg()
                            .cursor_pointer()
                            .bg(if is_local {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.set_draft_worktree_target(
                                        DraftWorktreeTarget::Local,
                                        true,
                                        cx,
                                    );
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(icon(Icon::Laptop, 13.0, theme.text_muted))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(if is_local {
                                                        FontWeight::MEDIUM
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(rgb(theme.text))
                                                    .child("Local checkout"),
                                            ),
                                    )
                                    .when(is_local, |el| {
                                        el.child(icon(Icon::Check, 12.0, theme.accent))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(theme.text_muted))
                                    .child(
                                        "Work directly in the project's primary working directory.",
                                    ),
                            ),
                    )
                    .child({
                        let init_base = selected_base.clone().or_else(|| default_base.clone());
                        div()
                            .id("pop-wt-new")
                            .w_full()
                            .px_2p5()
                            .py_2()
                            .rounded_lg()
                            .cursor_pointer()
                            .bg(if is_new_wt {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.set_draft_worktree_target(
                                        DraftWorktreeTarget::NewWorktree {
                                            base_ref: init_base.clone(),
                                        },
                                        false,
                                        cx,
                                    );
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(icon(Icon::GitBranch, 13.0, theme.accent))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(if is_new_wt {
                                                        FontWeight::MEDIUM
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(rgb(theme.text))
                                                    .child("New Git worktree"),
                                            ),
                                    )
                                    .when(is_new_wt, |el| {
                                        el.child(icon(Icon::Check, 12.0, theme.accent))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(theme.text_muted))
                                    .child(
                                        "Create an isolated branch & checkout on first message.",
                                    ),
                            )
                    }),
            );

        if is_new_wt {
            card = card
                .child(divider(theme))
                .child(section_heading("BRANCH & BASE REF", theme))
                .child(
                    div()
                        .px_1p5()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(theme.input_bg))
                        .border_1()
                        .border_color(rgb(theme.border_subtle))
                        .child(self.worktree_branch_input.clone()),
                );

            let branches: Vec<String> = snap
                .map(|s| s.branches.iter().take(16).cloned().collect())
                .unwrap_or_default();
            if !branches.is_empty() {
                let mut br_list = div()
                    .id("pop-wt-base-scroll")
                    .max_h(px(130.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_0p5();
                for (bidx, br) in branches.into_iter().enumerate() {
                    let sel = selected_base.as_deref() == Some(br.as_str());
                    let is_def = default_base.as_deref() == Some(br.as_str());
                    let br_pick = br.clone();
                    br_list = br_list.child(
                        div()
                            .id(SharedString::from(format!("pop-wt-base-{bidx}")))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if sel {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.set_draft_worktree_target(
                                        DraftWorktreeTarget::NewWorktree {
                                            base_ref: Some(br_pick.clone()),
                                        },
                                        false,
                                        cx,
                                    );
                                }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(if sel {
                                        rgb(theme.text)
                                    } else {
                                        rgb(theme.text_secondary)
                                    })
                                    .child(br),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .when(is_def, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(9.5))
                                                .text_color(rgb(theme.text_faint))
                                                .child("default"),
                                        )
                                    })
                                    .when(sel, |el| {
                                        el.child(icon(Icon::Check, 11.0, theme.accent))
                                    }),
                            ),
                    );
                }
                card = card.child(br_list);
            } else if self.loading_worktrees {
                card = card.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(10.5))
                        .text_color(rgb(theme.text_faint))
                        .child("Loading Git branches…"),
                );
            } else {
                card = card.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(10.5))
                        .text_color(rgb(theme.text_faint))
                        .child("Not a Git repository (worktrees require Git)."),
                );
            }
        }

        if let Some(s) = snap {
            let linked: Vec<_> = s.worktrees.iter().filter(|w| !w.is_main).collect();
            if !linked.is_empty() {
                card = card
                    .child(divider(theme))
                    .child(section_heading("EXISTING WORKTREES", theme));
                let mut wt_list = div()
                    .id("pop-wt-existing-scroll")
                    .max_h(px(130.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_0p5();
                for (widx, wt) in linked.into_iter().enumerate() {
                    let sel = matches!(
                        current_target,
                        DraftWorktreeTarget::ExistingWorktree { path, .. } if path == &wt.path
                    );
                    let wt_path = wt.path.clone();
                    let wt_branch = wt.branch.clone();
                    let wt_managed = wt.is_managed;
                    let label = wt
                        .branch
                        .clone()
                        .unwrap_or_else(|| format!("detached ({})", wt.head_sha));
                    wt_list = wt_list.child(
                        div()
                            .id(SharedString::from(format!("pop-wt-existing-{widx}")))
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if sel {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.set_draft_worktree_target(
                                        DraftWorktreeTarget::ExistingWorktree {
                                            path: wt_path.clone(),
                                            branch: wt_branch.clone(),
                                            managed: wt_managed,
                                        },
                                        true,
                                        cx,
                                    );
                                }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(icon(Icon::GitBranch, 11.5, theme.accent))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(11.0))
                                            .text_color(rgb(theme.text))
                                            .child(label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .when(wt.is_dirty, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(9.5))
                                                .text_color(rgb(theme.warning))
                                                .child("dirty"),
                                        )
                                    })
                                    .when(sel, |el| {
                                        el.child(icon(Icon::Check, 11.0, theme.accent))
                                    }),
                            ),
                    );
                }
                card = card.child(wt_list);
            }
        }

        card
    }

    pub(super) fn render_composer_autocomplete_overlay(
        &self,
        trigger: &ActiveTrigger,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let term_offset = if self.terminal_open {
            self.terminal_height_px
        } else {
            0.0
        };
        let img_offset = if !self.pending_images.is_empty() {
            72.0
        } else if !self.pending_files.is_empty() {
            50.0
        } else {
            0.0
        };
        let dock_offset = self.execution_dock_offset_px();
        let prompt_h = self.prompt_input.read(cx).rendered_height_px().max(22.0);
        // Dock flush against the top edge of the composer (or unified execution dock).
        let pb = 103.0 + prompt_h + term_offset + img_offset + dock_offset;

        let has_both_mention_kinds = trigger.kind == TriggerKind::Mention
            && self
                .composer_candidates
                .iter()
                .any(|c| c.kind == TriggerKind::Session)
            && self
                .composer_candidates
                .iter()
                .any(|c| c.kind == TriggerKind::File);

        let max_list_h = (self.window_height_px - pb - 64.0).clamp(140.0, 336.0);
        let estimated_h = if self.composer_candidates.is_empty() {
            36.0
        } else {
            let section_headers = if has_both_mention_kinds { 2.0 } else { 0.0 };
            let rows = self.composer_candidates.len() as f32;
            rows * 33.0 + section_headers * 22.0 + 4.0
        };
        let list_h = estimated_h.min(max_list_h);
        let is_scrollable = estimated_h > list_h + 4.0;

        let mut list = div()
            .id("composer-ac-scroll")
            .w_full()
            .h(px(list_h))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.composer_ac_scroll)
            .flex()
            .flex_col()
            .gap_0p5()
            .when(is_scrollable, |el| el.pb_3());

        if self.composer_candidates.is_empty() {
            let msg = match trigger.kind {
                TriggerKind::Mention | TriggerKind::Session | TriggerKind::File => {
                    "No matching sessions or files"
                }
                TriggerKind::Skill => "No matching skills",
                TriggerKind::Command => "No matching commands",
            };
            list = list.child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .text_size(px(13.0))
                    .text_color(rgb(theme.text_muted))
                    .child(msg),
            );
        } else {
            let mut prev_kind: Option<TriggerKind> = None;

            for (idx, item) in self.composer_candidates.iter().enumerate() {
                if has_both_mention_kinds && prev_kind != Some(item.kind) {
                    list = list.child(
                        div()
                            .flex_shrink_0()
                            .px_3()
                            .pt(if prev_kind.is_some() {
                                px(8.0)
                            } else {
                                px(2.0)
                            })
                            .pb(px(2.0))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme.text_faint))
                            .child(item.kind.heading()),
                    );
                }
                prev_kind = Some(item.kind);

                let sel = idx == self.composer_selected_idx;
                let leading: Option<gpui::AnyElement> = if let Some(sref) = &item.session_ref {
                    Some(
                        div()
                            .flex_shrink_0()
                            .w(px(18.0))
                            .h(px(16.0))
                            .rounded(px(4.0))
                            .bg(rgb(sref.badge_bg))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(9.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(sref.badge_fg))
                            .child(sref.badge_text.clone())
                            .into_any_element(),
                    )
                } else {
                    match item.kind {
                        TriggerKind::File | TriggerKind::Mention => {
                            let fkind = FileIconKind::from_filename(&item.label);
                            let (_, bytes) = fkind.svg_bytes();
                            let col = fkind.color(theme.is_dark);
                            Some(
                                svg()
                                    .data(bytes)
                                    .size(px(15.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(col))
                                    .into_any_element(),
                            )
                        }
                        TriggerKind::Skill => Some(
                            div()
                                .flex_shrink_0()
                                .child(icon(Icon::Sparkles, 13.5, 0xa855f7))
                                .into_any_element(),
                        ),
                        TriggerKind::Command => None,
                        TriggerKind::Session => Some(
                            div()
                                .flex_shrink_0()
                                .child(icon(
                                    Icon::MessageSquare,
                                    13.5,
                                    if theme.is_dark { 0x62a9bd } else { 0x2a6f82 },
                                ))
                                .into_any_element(),
                        ),
                    }
                };

                let label_weight = match item.kind {
                    TriggerKind::Command | TriggerKind::Skill => FontWeight::MEDIUM,
                    TriggerKind::File | TriggerKind::Mention | TriggerKind::Session => {
                        FontWeight::NORMAL
                    }
                };
                let label_color = if item.session_ref.is_some() {
                    if theme.is_dark { 0x1fa89e } else { 0x0f766e }
                } else {
                    theme.text
                };

                let mut row = div()
                    .id(SharedString::from(format!("composer-ac-{idx}")))
                    .flex_shrink_0()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .rounded_lg()
                    .cursor_pointer()
                    .bg(if sel {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2p5()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, w, cx| {
                            cx.stop_propagation();
                            this.accept_composer_candidate(idx, w, cx);
                        }),
                    );

                if let Some(el) = leading {
                    row = row.child(el);
                }

                if item.session_ref.is_some() {
                    row = row
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.0))
                                .font_weight(label_weight)
                                .text_color(rgb(label_color))
                                .child(item.label.clone()),
                        )
                        .when(!item.detail.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .max_w(px(240.0))
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(rgb(theme.text_muted))
                                    .child(item.detail.clone()),
                            )
                        });
                } else {
                    row = row
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(13.0))
                                .font_weight(label_weight)
                                .text_color(rgb(label_color))
                                .child(item.label.clone()),
                        )
                        .when(!item.detail.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.0))
                                    .text_color(rgb(theme.text_muted))
                                    .child(item.detail.clone()),
                            )
                        });
                }

                list = list.child(row);
            }
        }

        let fade_rgb = theme.surface_overlay << 8;
        let list_wrap = div()
            .relative()
            .w_full()
            .child(list)
            .when(is_scrollable, |el| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .flex()
                        .flex_col()
                        .child(div().h(px(7.0)).bg(rgba(fade_rgb | 0x26)))
                        .child(div().h(px(7.0)).bg(rgba(fade_rgb | 0x62)))
                        .child(div().h(px(7.0)).bg(rgba(fade_rgb | 0xa8)))
                        .child(div().h(px(7.0)).bg(rgba(fade_rgb | 0xe2))),
                )
            });

        let sheet = div()
            .id("composer-autocomplete-card")
            .occlude()
            .w_full()
            .px_2()
            .pt_2()
            .pb_1p5()
            .rounded_t_xl()
            .bg(rgb(theme.surface_overlay))
            .border_t_1()
            .border_l_1()
            .border_r_1()
            .border_color(rgb(theme.border_strong))
            .shadow_2xl()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(list_wrap);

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
                div().flex_1().min_w_0().px_6().child(
                    div()
                        .mx_auto()
                        .w_full()
                        .max_w(px(780.0))
                        .px_3p5()
                        .child(sheet),
                ),
            )
            .when(self.side_panel_open, |el| {
                el.child(div().w(px(self.side_panel_width_px)).flex_shrink_0())
            })
    }

    pub(super) fn render_project_menu_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let active_id = self.runtime_settings.active_project_id.clone();
        let no_proj_sel = active_id.is_none();
        let no_proj_count = self.thread_count_for_scope(None);
        let p = anim_progress(self.project_menu_opened_at, 115.0);

        let max_proj_h = (self.window_height_px - 220.0).max(120.0);
        let mut project_rows = div()
            .id("project-rows-scroll")
            .max_h(px(max_proj_h))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5();
        let all_projects = self.all_environment_projects();
        if all_projects.is_empty() {
            project_rows = project_rows.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .text_size(px(11.0))
                    .text_color(rgb(theme.text_muted))
                    .child("No project folders added yet"),
            );
        } else {
            for (p_env_id, p_env_label, p_is_remote, proj) in all_projects {
                let sel = p_env_id == self.active_env_id
                    && active_id.as_deref() == Some(proj.id.as_str());
                let eid_sel = p_env_id.clone();
                let pid_sel = proj.id.clone();
                let pid_rm = proj.id.clone();
                let eid_rm = p_env_id.clone();
                let count = self.thread_count_for_scope(Some(&proj.path));
                let path_sub = if p_is_remote {
                    format!("{p_env_label} · {}", shorten_home_path(&proj.path))
                } else {
                    shorten_home_path(&proj.path)
                };
                project_rows = project_rows.child(
                    div()
                        .id(SharedString::from(format!(
                            "proj-row-{}-{}",
                            p_env_id, proj.id
                        )))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if sel {
                            rgb(theme.row_active)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.switch_workspace_env_context(eid_sel.clone(), cx);
                                this.select_project(Some(pid_sel.clone()), cx);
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
                                    if p_is_remote {
                                        Icon::Server
                                    } else {
                                        Icon::Folder
                                    },
                                    13.5,
                                    if sel { theme.accent } else { theme.text_muted },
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
                                                .font_weight(if sel {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(rgb(theme.text))
                                                .child(proj.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(10.0))
                                                .text_color(rgb(theme.text_muted))
                                                .child(path_sub),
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
                                            .text_color(rgb(theme.text_muted))
                                            .child(format!("{count}")),
                                    )
                                })
                                .when(sel, |el| el.child(icon(Icon::Check, 12.5, theme.accent)))
                                .child(
                                    icon_btn_hover(
                                        format!("proj-rm-{}-{}", p_env_id, proj.id),
                                        20.0,
                                        theme.row_hover,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.remove_project_for_env(
                                                eid_rm.clone(),
                                                pid_rm.clone(),
                                                cx,
                                            );
                                        }),
                                    )
                                    .child(icon(Icon::X, 11.0, theme.text_muted)),
                                ),
                        ),
                );
            }
        }

        let active_env_id = self.active_env_id.clone();
        let active_env_label = self.env_display_name(&active_env_id);
        let active_env_is_remote = self.is_remote_active();
        let multi_env = self.env_store.environments.len() > 1;

        let mut env_rows = div().flex().flex_col().gap_0p5();
        if multi_env {
            for env in &self.env_store.environments {
                let is_curr = env.id == active_env_id;
                let st = self.env_states.get(&env.id);
                let online = st.is_some_and(|s| s.status.is_connected())
                    || (is_curr && self.daemon_online);
                let connecting = st.is_some_and(|s| {
                    matches!(s.status, crate::environments::EnvConnectionStatus::Connecting)
                });
                let dot_col = if online {
                    theme.success
                } else if connecting {
                    theme.warning
                } else {
                    theme.text_faint
                };
                let label = self.env_display_name(&env.id);
                let sub = if env.is_local {
                    "This machine".to_string()
                } else if online {
                    "Connected".to_string()
                } else if connecting {
                    "Connecting…".to_string()
                } else if !env.auto_connect {
                    "Paused · click to connect".to_string()
                } else {
                    "Offline".to_string()
                };
                let eid_click = env.id.clone();
                env_rows = env_rows.child(
                    div()
                        .id(SharedString::from(format!("env-switch-row-{}", env.id)))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if is_curr {
                            rgb(theme.row_active)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.select_workspace_environment(eid_click.clone(), cx);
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
                                    if env.is_local {
                                        Icon::Laptop
                                    } else {
                                        Icon::Server
                                    },
                                    13.5,
                                    if is_curr {
                                        theme.accent
                                    } else {
                                        theme.text_muted
                                    },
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
                                                .font_weight(if is_curr {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(rgb(theme.text))
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .size(px(5.0))
                                                        .rounded_full()
                                                        .bg(rgb(dot_col)),
                                                )
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(10.0))
                                                        .text_color(rgb(theme.text_muted))
                                                        .child(sub),
                                                ),
                                        ),
                                ),
                        )
                        .when(is_curr, |el| {
                            el.child(icon(Icon::Check, 12.5, theme.accent))
                        }),
                );
            }
        }

        let add_proj_env_id = active_env_id.clone();
        let add_proj_label = if active_env_is_remote {
            format!("Add folder on {active_env_label}…")
        } else {
            "Add project…".to_string()
        };
        let no_proj_sub = if multi_env {
            format!("Chat without a workspace on {active_env_label}")
        } else {
            "Chat without a workspace".to_string()
        };

        let card = popover_card("project-switcher-popover", 304.0, theme)
            .gap_1()
            .when(multi_env, |el| {
                el.child(section_heading("ENVIRONMENT", theme))
                    .child(env_rows)
                    .child(divider(theme))
            })
            .child(
                div()
                    .id("proj-mode-none")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if no_proj_sel {
                        rgb(theme.row_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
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
                                if no_proj_sel {
                                    theme.accent
                                } else {
                                    theme.text_muted
                                },
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if no_proj_sel {
                                                FontWeight::MEDIUM
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(theme.text))
                                            .child("No Project"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(theme.text_muted))
                                            .child(no_proj_sub),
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
                                        .text_color(rgb(theme.text_muted))
                                        .child(format!("{no_proj_count}")),
                                )
                            })
                            .when(no_proj_sel, |el| {
                                el.child(icon(Icon::Check, 12.5, theme.accent))
                            }),
                    ),
            )
            .child(divider(theme))
            .child(section_heading("PROJECTS", theme))
            .child(project_rows)
            .child(divider(theme))
            .child(
                div()
                    .id("proj-add-folder")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(theme.text))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.project_menu_open = false;
                            this.project_menu_opened_at = None;
                            if active_env_is_remote {
                                this.open_remote_project_modal(add_proj_env_id.clone(), cx);
                            } else {
                                this.open_add_project_picker(cx);
                            }
                        }),
                    )
                    .child(icon(Icon::FolderPlus, 13.5, theme.accent))
                    .child(add_proj_label),
            );

        let left_px = if self.sidebar_open {
            self.sidebar_width_px + 16.0
        } else {
            80.0
        };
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
                anchored()
                    .position(point(px(left_px), px(48.0)))
                    .snap_to_window_with_margin(px(8.0))
                    .child(div().opacity(p).child(card)),
            )
    }

    pub(super) fn render_workspace_card_popover_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let right_px = if self.side_panel_open { 356.0 } else { 16.0 };
        div()
            .id("workspace-card-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.workspace_card_popover_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .absolute()
                    .top(px(48.0))
                    .right(px(right_px))
                    .child(self.render_workspace_info_card(cx)),
            )
    }

    pub(super) fn render_lightbox_overlay(
        &self,
        image: Arc<Image>,
        filename: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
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
                    .bg(rgb(theme.surface_overlay))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_2xl()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                                    .text_color(rgb(theme.text_muted))
                                    .child(filename.unwrap_or_else(|| "Image Preview".into())),
                            )
                            .child(
                                icon_btn_hover("image-lightbox-close", 24.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.lightbox_image = None;
                                            cx.notify();
                                        }),
                                    )
                                    .child(icon(Icon::X, 14.0, theme.text_muted)),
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

    pub(super) fn render_new_session_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let p = ease_out_cubic(anim_progress(self.new_session_opened_at, 120.0));
        let items = self.build_new_session_items();
        let selected_idx = self
            .new_session_picker_idx
            .min(items.len().saturating_sub(1));
        let card_w = (self.window_width_px - 32.0).clamp(360.0, 560.0);
        let max_list_h = (self.window_height_px - 220.0).clamp(180.0, 360.0);

        let keycap = |label: &str| {
            div()
                .min_w(px(20.0))
                .h(px(20.0))
                .px_1()
                .rounded_sm()
                .bg(rgb(theme.surface_raised))
                .border_1()
                .border_color(rgb(theme.border_subtle))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.text_muted))
                .child(label.to_string())
        };

        let mut list = div()
            .id("new-session-modal-list")
            .w_full()
            .max_h(px(max_list_h))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.new_session_scroll)
            .px_2()
            .pb_2()
            .flex()
            .flex_col()
            .gap_0p5();

        for (idx, item) in items.into_iter().enumerate() {
            let is_selected = idx == selected_idx;
            let row_bg = if is_selected {
                rgb(theme.row_active)
            } else {
                rgba(0x00000000)
            };
            match item {
                NewSessionItem::Project {
                    env_id,
                    env_label,
                    project,
                    pinned,
                    is_current,
                    shortcut_digit,
                } => {
                    let eid = env_id.clone();
                    let pid = project.id.clone();
                    let pid_pin = project.id.clone();
                    let (badge_bg, badge_fg) = project_badge_palette(Some(&project.name));
                    let mono = project_monogram(Some(&project.name));
                    let subtitle = if is_current {
                        format!("Current · {env_label} · {}", project.path)
                    } else {
                        format!("{env_label} · {}", project.path)
                    };

                    list = list.child(
                        div()
                            .id(SharedString::from(format!("new-sess-proj-{idx}")))
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_2()
                            .rounded_lg()
                            .bg(row_bg)
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, w, cx| {
                                    cx.stop_propagation();
                                    this.start_new_session_in_project_on(
                                        eid.clone(),
                                        pid.clone(),
                                        w,
                                        cx,
                                    );
                                }),
                            )
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_start()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .mt(px(2.0))
                                            .w(px(22.0))
                                            .h(px(22.0))
                                            .flex_shrink_0()
                                            .rounded_md()
                                            .bg(rgb(badge_bg))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(badge_fg))
                                            .child(mono),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .w_full()
                                                    .truncate()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.text))
                                                    .child(project.name),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .truncate()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(theme.text_faint))
                                                    .child(subtitle),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("new-sess-pin-{idx}")))
                                            .w(px(22.0))
                                            .h(px(22.0))
                                            .rounded_md()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(rgb(theme.surface_raised)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_pin_project_in_modal(&pid_pin, cx);
                                                }),
                                            )
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon(
                                                Icon::Pin,
                                                13.0,
                                                if pinned {
                                                    theme.text
                                                } else {
                                                    theme.border_strong
                                                },
                                            )),
                                    )
                                    .when_some(shortcut_digit, |el, digit| {
                                        el.child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_1()
                                                .child(keycap("⌘"))
                                                .child(keycap(&digit.to_string())),
                                        )
                                    }),
                            ),
                    );
                }
                NewSessionItem::NoProject {
                    env_id,
                    env_label,
                    is_remote,
                    is_current,
                } => {
                    let eid = env_id.clone();
                    let label = if is_remote {
                        format!("No project · {env_label}")
                    } else {
                        "No project".to_string()
                    };
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("new-sess-noproj-{idx}")))
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_2()
                            .rounded_lg()
                            .bg(row_bg)
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, w, cx| {
                                    cx.stop_propagation();
                                    this.start_new_session_no_project_on(eid.clone(), w, cx);
                                }),
                            )
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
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
                                            .w(px(22.0))
                                            .h(px(22.0))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon(
                                                if is_remote {
                                                    Icon::Server
                                                } else {
                                                    Icon::DashedSquare
                                                },
                                                if is_remote { 14.5 } else { 16.0 },
                                                theme.text_muted,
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
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.text))
                                                    .child(label),
                                            )
                                            .when(is_current, |el| {
                                                el.child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(rgb(theme.text_faint))
                                                        .child("Current"),
                                                )
                                            }),
                                    ),
                            )
                            .when(!is_remote, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .child(keycap("⌥"))
                                        .child(keycap("⌘"))
                                        .child(keycap("N")),
                                )
                            }),
                    );
                }
                NewSessionItem::AddFolder {
                    env_id,
                    env_label,
                    is_remote,
                } => {
                    let eid = env_id.clone();
                    let label = if is_remote {
                        format!("Add folder on {env_label}…")
                    } else {
                        "Add project folder…".to_string()
                    };
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("new-sess-add-{idx}")))
                            .when(!is_remote, |el| {
                                el.mt_1()
                                    .pt_1p5()
                                    .border_t_1()
                                    .border_color(rgb(theme.border_subtle))
                            })
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .px_2p5()
                                    .py_2()
                                    .rounded_lg()
                                    .bg(row_bg)
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, w, cx| {
                                            cx.stop_propagation();
                                            this.close_new_session_modal(w, cx);
                                            if is_remote {
                                                this.open_remote_project_modal(eid.clone(), cx);
                                            } else {
                                                this.switch_workspace_env_context(
                                                    LOCAL_ENVIRONMENT_ID.to_string(),
                                                    cx,
                                                );
                                                this.open_add_project_picker(cx);
                                            }
                                        }),
                                    )
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .w(px(22.0))
                                            .h(px(22.0))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon(Icon::FolderPlus, 15.0, theme.text_muted)),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(rgb(theme.text_secondary))
                                            .child(label),
                                    ),
                            ),
                    );
                }
            }
        }

        div()
            .id("new-session-modal-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x00000066))
            .opacity(p)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| this.close_new_session_modal(w, cx)),
            )
            .child(
                div()
                    .id("new-session-modal-card")
                    .w(px(card_w))
                    .rounded_xl()
                    .bg(rgb(theme.surface_overlay))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_2xl()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // Header: back arrow + search input
                    .child(
                        div()
                            .w_full()
                            .px_3p5()
                            .py_2p5()
                            .border_b_1()
                            .border_color(rgb(theme.border_subtle))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                icon_btn_hover("new-session-back", 24.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            cx.stop_propagation();
                                            this.close_new_session_modal(w, cx);
                                        }),
                                    )
                                    .child(icon(Icon::ArrowLeft, 14.0, theme.text_muted)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.new_session_search_input.clone()),
                            )
                            .when(!self.new_session_search_query.is_empty(), |el| {
                                el.child(
                                    icon_btn_hover("new-session-clear", 22.0, theme.row_hover)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, w, cx| {
                                                cx.stop_propagation();
                                                this.new_session_search_query.clear();
                                                this.new_session_picker_idx = 0;
                                                this.new_session_search_input
                                                    .update(cx, |i, cx| i.clear(w, cx));
                                                cx.notify();
                                            }),
                                        )
                                        .child(icon(Icon::X, 12.0, theme.text_muted)),
                                )
                            }),
                    )
                    // Section header
                    .child(
                        div()
                            .px_4()
                            .pt_2p5()
                            .pb_1()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.text_faint))
                            .child("Projects"),
                    )
                    // Scrollable project rows
                    .child(list)
                    // Bottom shortcut hint bar
                    .child(
                        div()
                            .w_full()
                            .px_3p5()
                            .py_2()
                            .border_t_1()
                            .border_color(rgb(theme.border_subtle))
                            .bg(rgb(theme.surface))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .text_size(px(11.0))
                            .text_color(rgb(theme.text_muted))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(keycap("↑"))
                                    .child(keycap("↓"))
                                    .child("Navigate"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(keycap("Enter"))
                                    .child("Select"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(keycap("⌘"))
                                    .child(keycap("P"))
                                    .child("Pin"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(keycap("Backspace"))
                                    .child("Back"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(keycap("Esc"))
                                    .child("Close"),
                            ),
                    ),
            )
    }

    pub(super) fn render_remote_project_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let target_id = self
            .remote_project_target_env_id
            .as_deref()
            .unwrap_or(self.active_env_id.as_str());
        let env_label = self.env_display_name(target_id);

        div()
            .id("remote-project-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x05060ab8))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    cx.stop_propagation();
                    this.close_remote_project_modal(w, cx);
                }),
            )
            .child(
                div()
                    .id("remote-project-dialog")
                    .w(px(460.0))
                    .max_w_full()
                    .rounded_2xl()
                    .bg(rgb(theme.surface))
                    .border_1()
                    .border_color(rgb(theme.border_strong))
                    .shadow_2xl()
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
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
                                    .child(icon(Icon::FolderPlus, 15.0, theme.accent))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme.text))
                                            .child(format!("Add Project on {env_label}")),
                                    ),
                            )
                            .child(
                                icon_btn_hover("remote-project-close", 24.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.close_remote_project_modal(w, cx)
                                        }),
                                    )
                                    .child(icon(Icon::X, 13.5, theme.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child("Enter an absolute or ~/ directory path existing on the remote server."),
                    )
                    .child(self.remote_project_path_input.clone())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("remote-project-cancel")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(rgb(theme.surface_raised))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(theme.text_secondary))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.close_remote_project_modal(w, cx)
                                        }),
                                    )
                                    .child("Cancel"),
                            )
                            .child(
                                div()
                                    .id("remote-project-submit")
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
                                            let txt =
                                                this.remote_project_path_input.read(cx).text();
                                            this.submit_remote_project_path(txt, w, cx);
                                        }),
                                    )
                                    .child("Add Project"),
                            ),
                    ),
            )
    }
}

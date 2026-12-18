use super::helpers::*;
use super::ui_kit::icon_btn_hover;
use super::*;
use crate::icons::{Icon, icon, icon_rotated};
use chrono::Utc;
use dive_proto::{ApprovalDecision, ThreadSummary};
use gpui::{Context, FontWeight, MouseButton, SharedString, div, prelude::*, px, rgb, rgba};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const CARD_ROW_PITCH: f32 = 76.0;
const SLIM_ROW_PITCH: f32 = 30.0;
const SECTION_HEADER_PITCH: f32 = 34.0;

impl DiveApp {
    fn is_thread_working(&self, tid: ThreadId) -> bool {
        self.active_streams.contains_key(&tid)
    }

    fn thread_working_elapsed(&self, tid: ThreadId) -> Option<Duration> {
        self.active_streams
            .get(&tid)
            .map(|s| s.started_at.elapsed())
    }

    /// Unified pill-style action button shared by Snooze and Settle on sidebar rows/cards
    /// so icon size, height, padding, muted foreground, and hover highlight match seamlessly.
    fn sidebar_row_action_btn(
        id: SharedString,
        btn_icon: Icon,
        label: Option<&'static str>,
        highlighted: bool,
        theme: ThemePalette,
    ) -> gpui::Stateful<gpui::Div> {
        let fg = if highlighted {
            theme.text
        } else {
            theme.text_muted
        };
        let bg = if highlighted {
            rgb(theme.row_active)
        } else {
            rgba(0x00000000)
        };
        div()
            .id(id)
            .flex_shrink_0()
            .h(px(22.0))
            .when(label.is_some(), |el| el.px_1p5())
            .when(label.is_none(), |el| el.w(px(22.0)))
            .rounded_md()
            .cursor_pointer()
            .bg(bg)
            .hover(move |s| s.bg(rgb(theme.row_active)).text_color(rgb(theme.text)))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap_1()
            .text_size(px(11.5))
            .text_color(rgb(fg))
            .child(icon(btn_icon, 13.0, fg))
            .when_some(label, |el, txt| el.child(txt))
    }

    fn render_row_right_slot(
        &self,
        t: &ThreadSummary,
        is_active: bool,
        is_working: bool,
        is_unread: bool,
        is_card: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
        let tid = t.id;
        let now_utc = Utc::now();
        let is_settled = t.archived;
        let is_snoozed = t.is_snoozed(now_utc);
        let snooze_open = self.snooze_menu.is_some_and(|(id, _, _)| id == tid);
        let show_actions = self.hovered_thread == Some(tid) || snooze_open;

        if show_actions {
            if is_settled {
                return Self::sidebar_row_action_btn(
                    SharedString::from(format!("thread-settle-{}", tid.0)),
                    Icon::RotateCcw,
                    None,
                    is_active,
                    theme,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_archive_thread(tid, false, cx);
                    }),
                )
                .into_any_element();
            }

            let snooze_btn = Self::sidebar_row_action_btn(
                SharedString::from(format!("thread-snooze-{}", tid.0)),
                Icon::Clock,
                None,
                snooze_open,
                theme,
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if is_snoozed {
                        this.snooze_thread(tid, None, cx);
                    } else {
                        this.open_snooze_menu(tid, ev.position.x.into(), ev.position.y.into(), cx);
                    }
                }),
            );

            let settle_btn = Self::sidebar_row_action_btn(
                SharedString::from(format!("thread-settle-{}", tid.0)),
                Icon::Check,
                is_card.then_some("Settle"),
                false,
                theme,
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_archive_thread(tid, true, cx);
                }),
            );

            return div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_0p5()
                .child(snooze_btn)
                .child(settle_btn)
                .into_any_element();
        } else if is_snoozed && let Some(until) = t.snoozed_until {
            div()
                .flex_shrink_0()
                .h(px(22.0))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .text_size(px(11.0))
                .text_color(if is_active {
                    rgb(theme.text_muted)
                } else {
                    rgb(theme.text_faint)
                })
                .child(icon(
                    Icon::Clock,
                    11.0,
                    if is_active {
                        theme.text_muted
                    } else {
                        theme.text_faint
                    },
                ))
                .child(format_snooze_remaining(until, now_utc))
                .into_any_element()
        } else if is_working {
            let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 3.8) % std::f32::consts::TAU;
            let dur = self
                .thread_working_elapsed(tid)
                .map(format_working_duration)
                .unwrap_or_else(|| "0s".into());
            div()
                .flex_shrink_0()
                .h(px(20.0))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(icon_rotated(
                    Icon::CircleDashed,
                    12.5,
                    theme.accent,
                    spin_rad,
                ))
                .when(is_card, |el| {
                    el.child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.accent))
                            .child(format!("Working {dur}")),
                    )
                })
                .into_any_element()
        } else if is_unread {
            div()
                .flex_shrink_0()
                .h(px(20.0))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(icon(Icon::CircleCheck, 12.5, theme.success))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.success))
                        .child("Done"),
                )
                .into_any_element()
        } else {
            div()
                .flex_shrink_0()
                .min_w(px(22.0))
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_end()
                .text_size(px(11.0))
                .text_color(if is_active {
                    rgb(theme.text_muted)
                } else {
                    rgb(theme.text_faint)
                })
                .child(format_relative_active_time(t.updated_at, Utc::now()))
                .into_any_element()
        }
    }

    fn render_project_badge(
        label: Option<&str>,
        muted: bool,
        theme: ThemePalette,
    ) -> gpui::AnyElement {
        if label.is_none() {
            return div()
                .flex_shrink_0()
                .size(px(18.0))
                .flex()
                .items_center()
                .justify_center()
                .child(icon(Icon::DashedSquare, 15.0, theme.text_faint))
                .into_any_element();
        }
        let (bg, fg) = if muted {
            (theme.surface_raised, theme.text_faint)
        } else {
            project_badge_palette(label)
        };
        div()
            .flex_shrink_0()
            .size(px(18.0))
            .rounded(px(4.0))
            .bg(rgb(bg))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(9.0))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(fg))
            .child(project_monogram(label))
            .into_any_element()
    }

    /// T3-style rich 3-line card for Pinned, Active, and Working sessions in Settled view.
    fn render_session_card(
        &self,
        t: &ThreadSummary,
        motion: (f32, f32),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let tid = t.id;
        let is_active = self.active_thread == Some(tid);
        let is_hovered = self.hovered_thread == Some(tid);
        let menu_open = self.thread_menu.is_some_and(|(id, _, _)| id == tid)
            || self.snooze_menu.is_some_and(|(id, _, _)| id == tid);
        let is_working = self.is_thread_working(tid);
        let is_unread = !t.archived && self.unread_threads.contains(&tid);
        let is_gen = self.generating_titles.contains(&tid);
        let (title_display, show_caret, is_typing) = self.rendered_title(tid, &t.title);
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let proj_label = self.project_label_for_worktree(t.effective_project_root());
        let proj_text = proj_label.clone().unwrap_or_else(|| "No project".into());
        let brand_col = provider_brand_color(self.active_provider());
        let (offset_y, anim_opacity) = motion;

        // T3 Code receding logic: busy non-active cards step back to 70% opacity unless hovered.
        let base_opacity = if is_working && !is_active && !is_hovered && !menu_open {
            0.70
        } else {
            1.0
        };
        let title_emphasized = is_active || is_unread || is_hovered;

        div()
            .id(SharedString::from(format!("nav-card-{}", tid.0)))
            .relative()
            .top(px(offset_y))
            .opacity(base_opacity * anim_opacity)
            .w_full()
            .min_w_0()
            .px_2p5()
            .py_2()
            .rounded_lg()
            .cursor_pointer()
            .bg(if is_active || menu_open {
                rgb(theme.row_active)
            } else {
                rgba(0x00000000)
            })
            .border_1()
            .border_color(if is_active || menu_open {
                rgb(theme.border)
            } else {
                rgba(0x00000000)
            })
            .hover(move |s| s.bg(rgb(theme.row_hover)))
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                let next = hovering.then_some(tid);
                if (*hovering && this.hovered_thread != next)
                    || (!*hovering && this.hovered_thread == Some(tid))
                {
                    this.hovered_thread = next;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.select_thread(tid, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_thread_menu(tid, ev.position.x.into(), ev.position.y.into(), cx);
                }),
            )
            .flex()
            .flex_col()
            .gap_1()
            // Line 1: [Badge] project [pin]  ...  Working 58s / ✓ Done / 1h (or ✓ Settle on hover)
            .child(
                div()
                    .w_full()
                    .min_w_0()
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
                            .child(Self::render_project_badge(
                                proj_label.as_deref(),
                                false,
                                theme,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(rgb(theme.text_muted))
                                    .child(proj_text),
                            )
                            .when(t.pinned, |el| {
                                el.child(icon(Icon::Pin, 10.5, theme.text_faint))
                            }),
                    )
                    .child(
                        self.render_row_right_slot(t, is_active, is_working, is_unread, true, cx),
                    ),
            )
            // Line 2: Session title (slightly larger & clearer than metadata)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .when(t.is_isolated_worktree(), |el| {
                        el.child(div().flex_shrink_0().child(icon(
                            Icon::GitBranch,
                            11.0,
                            theme.accent,
                        )))
                    })
                    .when(is_gen, |el| {
                        el.child(div().flex_shrink_0().opacity(pulse).child(icon(
                            Icon::Sparkles,
                            11.5,
                            theme.accent,
                        )))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.0))
                            .font_weight(if is_active || is_unread {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if show_caret && is_typing {
                                rgb(theme.accent)
                            } else if title_emphasized {
                                rgb(theme.text)
                            } else {
                                rgb(theme.text_secondary)
                            })
                            .child(title_display),
                    )
                    .when(show_caret, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .w(px(1.5))
                                .h(px(13.0))
                                .rounded_full()
                                .bg(rgb(theme.accent)),
                        )
                    }),
            )
            // Line 3: [GitBranch] worktree-branch (for isolated worktrees) OR [Server/Laptop] Hostname
            .child({
                let is_wt = t.is_isolated_worktree();
                let is_remote = self.is_remote_active();
                let wt_label = if is_wt {
                    t.worktree_branch
                        .clone()
                        .or_else(|| {
                            t.worktree
                                .as_deref()
                                .and_then(|p| std::path::Path::new(p).file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                        })
                        .unwrap_or_else(|| "worktree".into())
                } else if is_remote {
                    self.active_env().name.clone()
                } else {
                    self.workspace_info.host_name.clone()
                };
                let line3_icon = if is_wt {
                    Icon::GitBranch
                } else if is_remote {
                    Icon::Server
                } else {
                    Icon::Laptop
                };
                div()
                    .w_full()
                    .min_w_0()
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
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .child(icon(
                                line3_icon,
                                11.5,
                                if is_wt {
                                    theme.accent
                                } else {
                                    theme.text_faint
                                },
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(if is_wt {
                                        rgb(theme.text_muted)
                                    } else {
                                        rgb(theme.text_faint)
                                    })
                                    .child(wt_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap_1p5()
                            .when(t.shared_in_ocean, |el| {
                                el.child(div().size(px(5.5)).rounded_full().bg(rgb(theme.accent)))
                            })
                            .child(icon(Icon::DiveMark, 13.0, brand_col)),
                    )
            })
    }

    /// Compact 1-line row for Settled sessions (muted monogram badge + title + relative time)
    /// or Projects-view nested rows.
    fn render_thread_row(
        &self,
        t: &ThreadSummary,
        show_monogram: bool,
        motion: (f32, f32),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let tid = t.id;
        let is_active = self.active_thread == Some(tid);
        let is_hovered = self.hovered_thread == Some(tid);
        let menu_open = self.thread_menu.is_some_and(|(id, _, _)| id == tid)
            || self.snooze_menu.is_some_and(|(id, _, _)| id == tid);
        let is_snoozed = t.is_snoozed(Utc::now());
        let is_unread = !t.archived && !is_snoozed && self.unread_threads.contains(&tid);
        let is_gen = self.generating_titles.contains(&tid);
        let (title_display, show_caret, is_typing) = self.rendered_title(tid, &t.title);
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let proj_label = show_monogram
            .then(|| self.project_label_for_worktree(t.effective_project_root()))
            .flatten();
        let (offset_y, anim_opacity) = motion;

        let base_opacity = if (t.archived || is_snoozed) && !is_active && !is_hovered && !menu_open
        {
            0.65
        } else {
            1.0
        };

        div()
            .id(SharedString::from(format!("nav-thread-{}", tid.0)))
            .relative()
            .top(px(offset_y))
            .opacity(base_opacity * anim_opacity)
            .w_full()
            .min_w_0()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .bg(if is_active || menu_open {
                rgb(theme.row_active)
            } else {
                rgba(0x00000000)
            })
            .hover(move |s| s.bg(rgb(theme.row_hover)))
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                let next = hovering.then_some(tid);
                if (*hovering && this.hovered_thread != next)
                    || (!*hovering && this.hovered_thread == Some(tid))
                {
                    this.hovered_thread = next;
                    cx.notify();
                }
            }))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1p5()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.select_thread(tid, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_thread_menu(tid, ev.position.x.into(), ev.position.y.into(), cx);
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .when(show_monogram, |el| {
                        el.child(Self::render_project_badge(
                            proj_label.as_deref(),
                            true,
                            theme,
                        ))
                    })
                    .when(t.is_isolated_worktree(), |el| {
                        el.child(div().flex_shrink_0().child(icon(
                            Icon::GitBranch,
                            11.0,
                            theme.accent,
                        )))
                    })
                    .when(is_gen, |el| {
                        el.child(div().flex_shrink_0().opacity(pulse).child(icon(
                            Icon::Sparkles,
                            11.5,
                            theme.accent,
                        )))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(if is_active || is_unread {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if show_caret && is_typing {
                                rgb(theme.accent)
                            } else if is_active || is_unread || is_hovered {
                                rgb(theme.text)
                            } else {
                                rgb(theme.text_muted)
                            })
                            .child(title_display),
                    )
                    .when(show_caret, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .w(px(1.5))
                                .h(px(12.0))
                                .rounded_full()
                                .bg(rgb(theme.accent)),
                        )
                    }),
            )
            .when(t.shared_in_ocean, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .size(px(5.5))
                        .rounded_full()
                        .bg(rgb(theme.accent)),
                )
            })
            .child(self.render_row_right_slot(
                t,
                is_active,
                self.is_thread_working(tid),
                is_unread,
                false,
                cx,
            ))
    }

    fn render_collapsible_section_header(
        id: &'static str,
        title: &'static str,
        count: usize,
        collapsed: bool,
        theme: ThemePalette,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .mt_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.row_hover)))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.text_muted))
                    .child(title),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(theme.text_faint))
                            .child(format!("{count}")),
                    )
                    .child(icon(
                        if collapsed {
                            Icon::ChevronRight
                        } else {
                            Icon::ChevronDown
                        },
                        12.0,
                        theme.text_faint,
                    )),
            )
    }

    fn render_show_more_btn(
        id: &'static str,
        remaining: usize,
        theme: ThemePalette,
    ) -> gpui::Stateful<gpui::Div> {
        let step = remaining.min(25);
        div()
            .id(id)
            .mt_1()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.row_hover)))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(rgb(theme.text_muted))
            .child(icon(Icon::ChevronDown, 12.5, theme.text_muted))
            .child(format!("Show {step} more"))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_project_group_header(
        &self,
        id: SharedString,
        new_id: SharedString,
        group_icon: Icon,
        icon_col: u32,
        label: String,
        label_col: u32,
        collapsed: bool,
        toggle_key: String,
        new_project_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        div()
            .id(id)
            .mt_1()
            .px_1p5()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.row_hover)))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_project_collapsed(toggle_key.clone(), cx)
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(icon(
                        if collapsed {
                            Icon::ChevronRight
                        } else {
                            Icon::ChevronDown
                        },
                        11.0,
                        theme.text_faint,
                    ))
                    .child(icon(group_icon, 12.5, icon_col))
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(label_col))
                            .child(label),
                    ),
            )
            .child(
                div()
                    .id(new_id)
                    .flex_shrink_0()
                    .size(px(20.0))
                    .rounded_sm()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(move |s| s.bg(rgb(theme.row_active)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.select_project(new_project_id.clone(), cx);
                        }),
                    )
                    .child(icon(Icon::Plus, 12.0, theme.text_muted)),
            )
    }

    fn visible_settled_threads<'a>(
        &self,
        settled: &'a [&'a ThreadSummary],
        searching: bool,
    ) -> (bool, Vec<&'a ThreadSummary>) {
        let collapsed = !searching && self.settled_section_collapsed;
        if collapsed {
            let open = self
                .active_thread
                .and_then(|id| settled.iter().copied().find(|t| t.id == id))
                .into_iter()
                .collect();
            return (true, open);
        }
        let limit = if searching {
            settled.len()
        } else {
            self.settled_visible_limit
        };
        let mut shown: Vec<&ThreadSummary> = settled.iter().copied().take(limit).collect();
        if let Some(open_id) = self.active_thread
            && !shown.iter().any(|t| t.id == open_id)
            && let Some(open) = settled.iter().copied().find(|t| t.id == open_id)
        {
            shown.push(open);
        }
        (false, shown)
    }

    fn visible_snoozed_threads<'a>(
        &self,
        snoozed: &'a [&'a ThreadSummary],
        searching: bool,
    ) -> (bool, Vec<&'a ThreadSummary>) {
        let collapsed = !searching && self.snoozed_section_collapsed;
        if collapsed {
            let open = self
                .active_thread
                .and_then(|id| snoozed.iter().copied().find(|t| t.id == id))
                .into_iter()
                .collect();
            return (true, open);
        }
        (false, snoozed.to_vec())
    }

    fn render_snoozed_shelf(
        &self,
        total_snoozed: usize,
        collapsed: bool,
        shown: &[&ThreadSummary],
        id_prefix: &'static str,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = self.theme();
        let mut shelf = div().flex().flex_col().gap_0p5().child(
            Self::render_collapsible_section_header(
                id_prefix,
                "Snoozed",
                total_snoozed,
                collapsed,
                theme,
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.snoozed_section_collapsed = !this.snoozed_section_collapsed;
                    cx.notify();
                }),
            ),
        );

        for t in shown {
            let motion = self.sidebar_motion.sample(t.id, now);
            shelf = shelf.child(self.render_thread_row(t, true, motion, cx));
        }
        shelf
    }

    fn render_settled_shelf(
        &self,
        total_settled: usize,
        collapsed: bool,
        shown: &[&ThreadSummary],
        id_prefix: &'static str,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = self.theme();
        let mut shelf = div().flex().flex_col().gap_0p5().child(
            Self::render_collapsible_section_header(
                id_prefix,
                "Settled",
                total_settled,
                collapsed,
                theme,
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.settled_section_collapsed = !this.settled_section_collapsed;
                    cx.notify();
                }),
            ),
        );

        for t in shown {
            let motion = self.sidebar_motion.sample(t.id, now);
            shelf = shelf.child(self.render_thread_row(t, true, motion, cx));
        }

        if !collapsed {
            let hidden = total_settled.saturating_sub(shown.len());
            if hidden > 0 {
                shelf = shelf.child(
                    Self::render_show_more_btn("settled-show-more", hidden, theme).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.settled_visible_limit += 25;
                            cx.notify();
                        }),
                    ),
                );
            }
        }
        shelf
    }

    pub(super) fn render_sidebar(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme();
        let now = Instant::now();
        let is_settings = self.settings_open.is_some();
        let pending_approvals = self
            .approvals
            .iter()
            .filter(|(_, d)| *d == ApprovalDecision::Pending)
            .count();

        let search_q = self.sidebar_search_query.trim().to_ascii_lowercase();
        let searching = !search_q.is_empty();
        let matches = |t: &&ThreadSummary| {
            thread_matches_search_query(t, &self.runtime_settings.projects, &search_q)
        };

        // T3 Code partition priority: settled -> snoozed -> pinned -> working (unpinned running) -> active.
        // Each section stays ordered newest -> oldest (snoozed ordered soonest wake-up first).
        let now_utc = Utc::now();
        let mut pinned: Vec<ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| !t.archived && !t.is_snoozed(now_utc) && t.pinned)
            .filter(matches)
            .cloned()
            .collect();
        let mut unpinned: Vec<ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| !t.archived && !t.is_snoozed(now_utc) && !t.pinned)
            .filter(matches)
            .cloned()
            .collect();
        let mut snoozed: Vec<ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| t.is_snoozed(now_utc))
            .filter(matches)
            .cloned()
            .collect();
        let mut settled: Vec<ThreadSummary> = self
            .threads
            .iter()
            .filter(|t| t.archived)
            .filter(matches)
            .cloned()
            .collect();
        pinned.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        unpinned.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        snoozed.sort_by_key(|t| t.snoozed_until);
        settled.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let total_matches = pinned.len() + unpinned.len() + snoozed.len() + settled.len();

        let skel_alpha = 0.35 + 0.35 * (self.anim_epoch.elapsed().as_secs_f32() * 3.8).sin().abs();
        let mut threads_col = div().min_h_full().w_full().flex().flex_col().gap_0p5();

        if !self.initial_sync_done {
            for (i, w) in [(0, 148.0), (1, 184.0), (2, 126.0)] {
                threads_col = threads_col.child(
                    div()
                        .id(SharedString::from(format!("sidebar-skel-{i}")))
                        .px_2()
                        .py_2()
                        .child(
                            div()
                                .h(px(10.0))
                                .w(px(w))
                                .rounded_full()
                                .opacity(skel_alpha)
                                .bg(rgb(theme.row_active)),
                        ),
                );
            }
        } else if self.sidebar_view_mode == SidebarViewMode::Settled {
            let (working, active): (Vec<ThreadSummary>, Vec<ThreadSummary>) = unpinned
                .into_iter()
                .partition(|t| self.is_thread_working(t.id));

            let w_collapsed = !searching && self.working_section_collapsed;
            let visible_working: Vec<&ThreadSummary> = if w_collapsed {
                self.active_thread
                    .and_then(|id| working.iter().find(|t| t.id == id))
                    .into_iter()
                    .collect()
            } else {
                working.iter().collect()
            };
            let snoozed_refs: Vec<&ThreadSummary> = snoozed.iter().collect();
            let (sn_collapsed, visible_snoozed) =
                self.visible_snoozed_threads(&snoozed_refs, searching);
            let settled_refs: Vec<&ThreadSummary> = settled.iter().collect();
            let (s_collapsed, visible_settled) =
                self.visible_settled_threads(&settled_refs, searching);

            // Compute deterministic visual positions and sync FLIP / cross-section animations.
            let mut layout: Vec<(ThreadId, SidebarBucket, f32)> = Vec::new();
            let mut cursor_y = 0.0f32;
            for t in &pinned {
                layout.push((t.id, SidebarBucket::Pinned, cursor_y));
                cursor_y += CARD_ROW_PITCH;
            }
            if !pinned.is_empty() && !active.is_empty() {
                cursor_y += 9.0;
            }
            for t in &active {
                layout.push((t.id, SidebarBucket::Active, cursor_y));
                cursor_y += CARD_ROW_PITCH;
            }
            if !working.is_empty() {
                cursor_y += SECTION_HEADER_PITCH;
                for t in &visible_working {
                    layout.push((t.id, SidebarBucket::Working, cursor_y));
                    cursor_y += CARD_ROW_PITCH;
                }
            }
            if !snoozed.is_empty() {
                cursor_y += SECTION_HEADER_PITCH;
                for t in &visible_snoozed {
                    layout.push((t.id, SidebarBucket::Snoozed, cursor_y));
                    cursor_y += SLIM_ROW_PITCH;
                }
            }
            if !settled.is_empty() {
                cursor_y += SECTION_HEADER_PITCH;
                for t in &visible_settled {
                    layout.push((t.id, SidebarBucket::Settled, cursor_y));
                    cursor_y += SLIM_ROW_PITCH;
                }
            }
            if self.sidebar_motion.sync(&layout, now) {
                self.ensure_anim_loop(cx);
            }

            if pinned.is_empty()
                && active.is_empty()
                && working.is_empty()
                && snoozed.is_empty()
                && settled.is_empty()
            {
                threads_col = threads_col.child(
                    div()
                        .px_2p5()
                        .py_3()
                        .text_xs()
                        .text_color(rgb(theme.text_faint))
                        .child(if searching {
                            "No matching sessions"
                        } else {
                            "No sessions yet"
                        }),
                );
            } else {
                if !pinned.is_empty() {
                    let mut cards = div().flex().flex_col().gap_1();
                    for t in &pinned {
                        let motion = self.sidebar_motion.sample(t.id, now);
                        cards = cards.child(self.render_session_card(t, motion, cx));
                    }
                    threads_col = threads_col.child(cards);
                    if !active.is_empty() {
                        threads_col = threads_col
                            .child(div().mx_2().my_1().h(px(1.0)).bg(rgb(theme.border_subtle)));
                    }
                }

                if !active.is_empty() {
                    let mut cards = div().flex().flex_col().gap_1();
                    for t in &active {
                        let motion = self.sidebar_motion.sample(t.id, now);
                        cards = cards.child(self.render_session_card(t, motion, cx));
                    }
                    threads_col = threads_col.child(cards);
                }

                if !working.is_empty() || !snoozed.is_empty() || !settled.is_empty() {
                    threads_col = threads_col.child(div().flex_1().min_h(px(8.0)));
                }

                if !working.is_empty() {
                    threads_col = threads_col.child(
                        Self::render_collapsible_section_header(
                            "toggle-working-section",
                            "Working",
                            working.len(),
                            w_collapsed,
                            theme,
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.working_section_collapsed = !this.working_section_collapsed;
                                cx.notify();
                            }),
                        ),
                    );
                    if !visible_working.is_empty() {
                        let mut cards = div().flex().flex_col().gap_1().pt_0p5();
                        for t in visible_working {
                            let motion = self.sidebar_motion.sample(t.id, now);
                            cards = cards.child(self.render_session_card(t, motion, cx));
                        }
                        threads_col = threads_col.child(cards);
                    }
                }

                if !snoozed.is_empty() {
                    threads_col = threads_col.child(self.render_snoozed_shelf(
                        snoozed.len(),
                        sn_collapsed,
                        &visible_snoozed,
                        "toggle-snoozed-section",
                        now,
                        cx,
                    ));
                }

                if !settled.is_empty() {
                    threads_col = threads_col.child(self.render_settled_shelf(
                        settled.len(),
                        s_collapsed,
                        &visible_settled,
                        "toggle-settled-section",
                        now,
                        cx,
                    ));
                }
            }
        } else {
            // Projects view: grouped under collapsible project folders + No Project + Snoozed + Settled shelves.
            let snoozed_refs: Vec<&ThreadSummary> = snoozed.iter().collect();
            let (sn_collapsed, visible_snoozed) =
                self.visible_snoozed_threads(&snoozed_refs, searching);
            let settled_refs: Vec<&ThreadSummary> = settled.iter().collect();
            let (s_collapsed, visible_settled) =
                self.visible_settled_threads(&settled_refs, searching);

            let mut layout: Vec<(ThreadId, SidebarBucket, f32)> = Vec::new();
            let mut cursor_y = 0.0f32;
            for t in &pinned {
                layout.push((t.id, SidebarBucket::Pinned, cursor_y));
                cursor_y += SLIM_ROW_PITCH;
            }
            for t in &unpinned {
                layout.push((t.id, SidebarBucket::Projects, cursor_y));
                cursor_y += SLIM_ROW_PITCH;
            }
            for t in &visible_snoozed {
                layout.push((t.id, SidebarBucket::Snoozed, cursor_y));
                cursor_y += SLIM_ROW_PITCH;
            }
            for t in &visible_settled {
                layout.push((t.id, SidebarBucket::Settled, cursor_y));
                cursor_y += SLIM_ROW_PITCH;
            }
            if self.sidebar_motion.sync(&layout, now) {
                self.ensure_anim_loop(cx);
            }

            if !pinned.is_empty() {
                threads_col = threads_col.child(
                    div()
                        .px_2()
                        .pt_1()
                        .pb_0p5()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.text_muted))
                        .child("PINNED"),
                );
                for t in &pinned {
                    let motion = self.sidebar_motion.sample(t.id, now);
                    threads_col = threads_col.child(self.render_thread_row(t, true, motion, cx));
                }
                threads_col = threads_col.child(div().h(px(6.0)));
            }

            let mut seen_paths = HashSet::new();
            let mut shown_any = false;
            for proj in &self.runtime_settings.projects {
                seen_paths.insert(proj.path.clone());
                let group: Vec<&ThreadSummary> = unpinned
                    .iter()
                    .filter(|t| t.effective_project_root() == Some(proj.path.as_str()))
                    .collect();
                let name_hit = searching && proj.name.to_ascii_lowercase().contains(&search_q);
                if searching && group.is_empty() && !name_hit {
                    continue;
                }
                shown_any = true;
                let collapsed = !searching && self.collapsed_projects.contains(&proj.id);
                threads_col = threads_col.child(self.render_project_group_header(
                    SharedString::from(format!("grp-hdr-{}", proj.id)),
                    SharedString::from(format!("grp-new-{}", proj.id)),
                    Icon::Folder,
                    theme.accent,
                    proj.name.clone(),
                    theme.text_secondary,
                    collapsed,
                    proj.id.clone(),
                    Some(proj.id.clone()),
                    cx,
                ));
                if !collapsed {
                    if group.is_empty() {
                        threads_col = threads_col.child(
                            div()
                                .pl_6()
                                .py_1()
                                .text_size(px(11.0))
                                .text_color(rgb(theme.text_faint))
                                .child("No sessions"),
                        );
                    } else {
                        for t in group {
                            let motion = self.sidebar_motion.sample(t.id, now);
                            threads_col = threads_col.child(
                                div()
                                    .pl_3()
                                    .child(self.render_thread_row(t, false, motion, cx)),
                            );
                        }
                    }
                }
            }

            let orphans: Vec<&ThreadSummary> = unpinned
                .iter()
                .filter(|t| {
                    t.effective_project_root()
                        .is_some_and(|w| !seen_paths.contains(w))
                })
                .collect();
            if !orphans.is_empty() {
                shown_any = true;
                threads_col = threads_col.child(
                    div()
                        .mt_1p5()
                        .px_2()
                        .py_1()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.text_muted))
                        .child("OTHER FOLDERS"),
                );
                for t in orphans {
                    let motion = self.sidebar_motion.sample(t.id, now);
                    threads_col = threads_col.child(
                        div()
                            .pl_3()
                            .child(self.render_thread_row(t, true, motion, cx)),
                    );
                }
            }

            let no_proj: Vec<&ThreadSummary> = unpinned
                .iter()
                .filter(|t| t.effective_project_root().is_none())
                .collect();
            if !searching || !no_proj.is_empty() {
                shown_any = true;
                let np_key = "__no_project__".to_string();
                let collapsed = !searching && self.collapsed_projects.contains(&np_key);
                threads_col = threads_col.child(self.render_project_group_header(
                    "grp-hdr-no-project".into(),
                    "grp-new-no-project".into(),
                    Icon::MessageSquare,
                    theme.text_muted,
                    "No Project".into(),
                    theme.text_muted,
                    collapsed,
                    np_key,
                    None,
                    cx,
                ));
                if !collapsed {
                    for t in no_proj {
                        let motion = self.sidebar_motion.sample(t.id, now);
                        threads_col = threads_col.child(
                            div()
                                .pl_3()
                                .child(self.render_thread_row(t, false, motion, cx)),
                        );
                    }
                }
            }
            if searching && !shown_any && pinned.is_empty() && snoozed.is_empty() && settled.is_empty()
            {
                threads_col = threads_col.child(
                    div()
                        .px_2p5()
                        .py_3()
                        .text_xs()
                        .text_color(rgb(theme.text_faint))
                        .child("No matching sessions"),
                );
            }

            if !snoozed.is_empty() || !settled.is_empty() {
                threads_col = threads_col.child(div().flex_1().min_h(px(8.0)));
            }
            if !snoozed.is_empty() {
                threads_col = threads_col.child(self.render_snoozed_shelf(
                    snoozed.len(),
                    sn_collapsed,
                    &visible_snoozed,
                    "toggle-projects-snoozed-section",
                    now,
                    cx,
                ));
            }
            if !settled.is_empty() {
                threads_col = threads_col.child(self.render_settled_shelf(
                    settled.len(),
                    s_collapsed,
                    &visible_settled,
                    "toggle-archived-section",
                    now,
                    cx,
                ));
            }
        }

        let status_color = if self.daemon_online {
            theme.success
        } else {
            theme.warning
        };

        let active_env = self.active_env();
        let env_name = active_env.name.clone();
        let env_is_remote = !active_env.is_local;
        let route_badge = self.active_route_summary(&self.active_env_id).map(|(lbl, rtt)| {
            match rtt {
                Some(ms) if env_is_remote => format!("{lbl} · {ms}ms"),
                _ if env_is_remote => lbl,
                _ => {
                    let remote_online = self
                        .env_store
                        .environments
                        .iter()
                        .filter(|e| !e.is_local)
                        .filter(|e| {
                            self.env_states
                                .get(&e.id)
                                .is_some_and(|s| s.status.is_connected())
                        })
                        .count();
                    if remote_online > 0 {
                        format!("+{remote_online} remote")
                    } else {
                        "Local".into()
                    }
                }
            }
        });
        let env_dot_color = if self.daemon_online {
            theme.success
        } else if matches!(
            self.active_env_state().map(|s| &s.status),
            Some(EnvConnectionStatus::Error(_))
        ) {
            theme.error
        } else {
            theme.warning
        };

        div()
            .w(px(self.sidebar_width_px))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(theme.sidebar))
            .border_r_1()
            .border_color(rgb(theme.border_subtle))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .pl(px(78.0))
                    .pr_2p5()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .child(
                        icon_btn_hover("sidebar-collapse-btn", 26.0, theme.row_hover)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.set_sidebar_open(false, cx)),
                            )
                            .child(icon(Icon::PanelLeft, 15.0, theme.text_muted)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_3p5()
                    .pb_1p5()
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
                            .child(icon(Icon::DiveMark, 17.0, theme.accent))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.text))
                                    .child("Dive"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_2p5()
                    .pb_2()
                    .child(
                        div()
                            .id("sidebar-env-switcher")
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_lg()
                            .cursor_pointer()
                            .bg(if self.env_switcher_open {
                                rgb(theme.row_active)
                            } else if env_is_remote {
                                rgb(theme.accent_surface)
                            } else {
                                rgb(theme.surface)
                            })
                            .border_1()
                            .border_color(if self.env_switcher_open || env_is_remote {
                                rgb(theme.accent)
                            } else {
                                rgb(theme.border_subtle)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1p5()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.toggle_env_switcher(cx)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .size(px(6.5))
                                            .rounded_full()
                                            .bg(rgb(env_dot_color)),
                                    )
                                    .child(icon(
                                        if env_is_remote {
                                            Icon::Server
                                        } else {
                                            Icon::Laptop
                                        },
                                        12.5,
                                        if env_is_remote {
                                            theme.accent
                                        } else {
                                            theme.text_muted
                                        },
                                    ))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.text))
                                            .child(env_name),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .when_some(route_badge, |el, badge_txt| {
                                        el.child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(if env_is_remote {
                                                    rgb(theme.accent)
                                                } else {
                                                    rgb(theme.text_faint)
                                                })
                                                .child(badge_txt),
                                        )
                                    })
                                    .child(icon(Icon::ChevronDown, 12.0, theme.text_faint)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_2p5()
                    .pb_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .id("sidebar-search-bar")
                            .flex_1()
                            .min_w_0()
                            .h(px(30.0))
                            .px_2()
                            .rounded_lg()
                            .bg(if searching {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("sidebar-search-icon")
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.focus_session_search(w, cx)
                                        }),
                                    )
                                    .child(icon(
                                        Icon::Search,
                                        14.5,
                                        if searching {
                                            theme.text
                                        } else {
                                            theme.text_muted
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.sidebar_search_input.clone()),
                            )
                            .when(searching, |el| {
                                el.child(
                                    icon_btn_hover("sidebar-search-clear", 18.0, theme.row_active)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, w, cx| {
                                                cx.stop_propagation();
                                                this.clear_sidebar_search(w, cx);
                                            }),
                                        )
                                        .child(icon(Icon::X, 11.5, theme.text_muted)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap_0p5()
                            .child(
                                icon_btn_hover("sidebar-add-project", 28.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.open_add_project_picker(cx)
                                        }),
                                    )
                                    .child(icon(Icon::Folder, 15.0, theme.text_muted)),
                            )
                            .child(
                                icon_btn_hover("header-new-thread", 28.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.open_new_session_modal(w, cx);
                                        }),
                                    )
                                    .child(icon(Icon::SquarePen, 15.0, theme.text_muted)),
                            ),
                    ),
            )
            .when(
                searching || self.sidebar_view_mode == SidebarViewMode::Projects,
                |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px_3p5()
                            .pb_1()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.text_faint))
                            .child(if searching {
                                format!("Search Results ({total_matches})")
                            } else {
                                "Projects".into()
                            }),
                    )
                },
            )
            .child(
                div()
                    .id("sidebar-threads-scroll")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .px_2p5()
                    .pt_0p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(threads_col),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .p_2()
                    .border_t_1()
                    .border_color(rgb(theme.border_subtle))
                    .child(
                        div()
                            .id("sidebar-settings-btn")
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if is_settings {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    let next = this
                                        .settings_open
                                        .is_none()
                                        .then_some(SettingsTab::General);
                                    this.set_settings_open(next, cx);
                                }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(icon(
                                        Icon::Settings,
                                        14.0,
                                        if is_settings {
                                            theme.text
                                        } else {
                                            theme.text_muted
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if is_settings {
                                                rgb(theme.text)
                                            } else {
                                                rgb(theme.text_muted)
                                            })
                                            .child("Settings"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .when(pending_approvals > 0, |el| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_full()
                                                .bg(rgb(theme.warning))
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0x111217))
                                                .child(format!("{pending_approvals}")),
                                        )
                                    })
                                    .child(
                                        div().size(px(6.5)).rounded_full().bg(rgb(status_color)),
                                    ),
                            ),
                    ),
            )
    }
}

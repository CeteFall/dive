use super::helpers::*;
use super::ui_kit::icon_btn;
use super::*;
use crate::icons::{Icon, icon};
use chrono::Utc;
use dive_proto::{ApprovalDecision, ThreadSummary};
use gpui::{Context, FontWeight, MouseButton, SharedString, div, prelude::*, px, rgb, rgba};
use std::collections::HashSet;

impl DiveApp {
    fn render_row_right_slot(
        &self,
        t: &ThreadSummary,
        is_active: bool,
        menu_open: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let tid = t.id;
        let show_more = self.hovered_thread == Some(tid) || menu_open;
        if show_more {
            div()
                .id(SharedString::from(format!("thread-more-{}", tid.0)))
                .flex_shrink_0()
                .size(px(22.0))
                .rounded_sm()
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .bg(if menu_open { rgb(0x282d3d) } else { rgba(0x00000000) })
                .hover(|s| s.bg(rgb(0x252a38)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        let y: f32 = ev.position.y.into();
                        this.open_thread_menu(tid, MenuAnchor::Sidebar, y - 12.0, cx);
                    }),
                )
                .child(icon(
                    Icon::MoreHorizontal,
                    13.0,
                    if menu_open || is_active { 0xd1d5db } else { 0x8b92a5 },
                ))
                .into_any_element()
        } else {
            div()
                .flex_shrink_0()
                .min_w(px(22.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_end()
                .text_size(px(11.0))
                .text_color(if is_active { rgb(0x8b92a5) } else { rgb(0x6b7280) })
                .child(format_relative_active_time(t.updated_at, Utc::now()))
                .into_any_element()
        }
    }

    fn render_monogram_badge(label: Option<&str>, muted: bool) -> impl IntoElement {
        let (bg, fg) = if muted {
            (0x1b1e26, 0x6b7280)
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
    }

    /// T3-style rich 3-line card for active / Working sessions in Settled view.
    fn render_working_card(&self, t: &ThreadSummary, cx: &mut Context<Self>) -> impl IntoElement {
        let tid = t.id;
        let is_active = self.active_thread == Some(tid);
        let menu_open = self
            .thread_menu
            .is_some_and(|(id, a)| id == tid && a == MenuAnchor::Sidebar);
        let is_streaming = self.streaming.as_ref().is_some_and(|s| s.thread_id == tid)
            || (self.sending_prompt && is_active);
        let is_gen = self.generating_title == Some(tid);
        let (title_display, show_caret, is_typing) = self.rendered_title(tid, &t.title);
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let proj_label = self.project_label_for_worktree(t.worktree.as_deref());
        let proj_text = proj_label.clone().unwrap_or_else(|| "No Project".into());
        let brand_col = provider_brand_color(self.active_provider());

        div()
            .id(SharedString::from(format!("nav-card-{}", tid.0)))
            .w_full()
            .min_w_0()
            .px_2p5()
            .py_2()
            .rounded_lg()
            .cursor_pointer()
            .bg(if is_active || menu_open {
                rgb(0x1b1e28)
            } else {
                rgba(0x00000000)
            })
            .hover(|s| s.bg(rgb(0x161922)))
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                let next = hovering.then_some(tid);
                if (*hovering && this.hovered_thread != next)
                    || (!*hovering && this.hovered_thread == Some(tid))
                {
                    this.hovered_thread = next;
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.select_thread(tid, cx)))
            .flex()
            .flex_col()
            .gap_1()
            // Line 1: [DE] dive  ...  47m (or ... on hover)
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
                            .child(Self::render_monogram_badge(proj_label.as_deref(), false))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(rgb(0x8b92a5))
                                    .child(proj_text),
                            )
                            .when(is_streaming, |el| {
                                el.child(div().flex_shrink_0().size(px(6.0)).rounded_full().opacity(pulse).bg(rgb(0x38bdf8)))
                            }),
                    )
                    .child(self.render_row_right_slot(t, is_active, menu_open, cx)),
            )
            // Line 2: Session title
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .when(is_gen, |el| el.child(div().flex_shrink_0().opacity(pulse).child(icon(Icon::Sparkles, 11.5, 0x38bdf8))))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(if is_active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                            .text_color(if show_caret && is_typing {
                                rgb(0xe0f2fe)
                            } else if is_active {
                                rgb(0xf9fafb)
                            } else {
                                rgb(0xe5e7eb)
                            })
                            .child(title_display),
                    )
                    .when(show_caret, |el| el.child(div().flex_shrink_0().w(px(1.5)).h(px(12.0)).rounded_full().bg(rgb(0x38bdf8)))),
            )
            // Line 3: [Laptop] Hostname  ...  [Ocean/Brand mark]
            .child(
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
                            .child(icon(Icon::Laptop, 11.5, 0x6b7280))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0x6b7280))
                                    .child(self.workspace_info.host_name.clone()),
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
                                el.child(div().size(px(5.5)).rounded_full().bg(rgb(0x38bdf8)))
                            })
                            .child(icon(Icon::DiveMark, 13.0, brand_col)),
                    ),
            )
    }

    /// Compact 1-line row for Settled sessions (muted monogram badge + title + relative time)
    /// or Projects-view nested rows.
    fn render_thread_row(
        &self,
        t: &ThreadSummary,
        show_monogram: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tid = t.id;
        let is_active = self.active_thread == Some(tid);
        let menu_open = self
            .thread_menu
            .is_some_and(|(id, a)| id == tid && a == MenuAnchor::Sidebar);
        let is_gen = self.generating_title == Some(tid);
        let (title_display, show_caret, is_typing) = self.rendered_title(tid, &t.title);
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let proj_label = show_monogram
            .then(|| self.project_label_for_worktree(t.worktree.as_deref()))
            .flatten();

        div()
            .id(SharedString::from(format!("nav-thread-{}", tid.0)))
            .w_full()
            .min_w_0()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .bg(if is_active || menu_open {
                rgb(0x1b1e28)
            } else {
                rgba(0x00000000)
            })
            .hover(|s| s.bg(rgb(0x161922)))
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
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.select_thread(tid, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .when(show_monogram, |el| el.child(Self::render_monogram_badge(proj_label.as_deref(), true)))
                    .when(is_gen, |el| el.child(div().flex_shrink_0().opacity(pulse).child(icon(Icon::Sparkles, 11.5, 0x38bdf8))))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(if is_active { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                            .text_color(if show_caret && is_typing {
                                rgb(0xe0f2fe)
                            } else if is_active {
                                rgb(0xf3f4f6)
                            } else {
                                rgb(0x9ca3af)
                            })
                            .child(title_display),
                    )
                    .when(show_caret, |el| el.child(div().flex_shrink_0().w(px(1.5)).h(px(12.0)).rounded_full().bg(rgb(0x38bdf8)))),
            )
            .when(t.shared_in_ocean, |el| el.child(div().flex_shrink_0().size(px(5.5)).rounded_full().bg(rgb(0x38bdf8))))
            .child(self.render_row_right_slot(t, is_active, menu_open, cx))
    }

    fn render_collapsible_section_header(
        id: &'static str,
        title: &'static str,
        count: usize,
        collapsed: bool,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .mt_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x151821)))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0x9ca3af)).child(title))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(div().text_size(px(11.0)).text_color(rgb(0x6b7280)).child(format!("{count}")))
                    .child(icon(if collapsed { Icon::ChevronRight } else { Icon::ChevronDown }, 12.0, 0x6b7280)),
            )
    }

    fn render_show_more_btn(id: &'static str, remaining: usize) -> gpui::Stateful<gpui::Div> {
        let step = remaining.min(25);
        div()
            .id(id)
            .mt_1()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x151821)))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(rgb(0x8b92a5))
            .child(icon(Icon::ChevronDown, 12.5, 0x8b92a5))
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
        div()
            .id(id)
            .mt_1()
            .px_1p5()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x151821)))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.toggle_project_collapsed(toggle_key.clone(), cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(icon(if collapsed { Icon::ChevronRight } else { Icon::ChevronDown }, 11.0, 0x6b7280))
                    .child(icon(group_icon, 12.5, icon_col))
                    .child(div().truncate().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(label_col)).child(label)),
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
                    .hover(|s| s.bg(rgb(0x232736)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.select_project(new_project_id.clone(), cx);
                        }),
                    )
                    .child(icon(Icon::Plus, 12.0, 0x8b92a5)),
            )
    }

    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_settings = self.settings_open.is_some();
        let pending_approvals = self
            .approvals
            .iter()
            .filter(|(_, d)| *d == ApprovalDecision::Pending)
            .count();

        let search_q = self.sidebar_search_query.trim().to_ascii_lowercase();
        let searching = !search_q.is_empty();
        let matches = |t: &&ThreadSummary| thread_matches_search_query(t, &self.runtime_settings.projects, &search_q);

        let pinned: Vec<&ThreadSummary> = self.threads.iter().filter(|t| !t.archived && t.pinned).filter(matches).collect();
        let regular: Vec<&ThreadSummary> = self.threads.iter().filter(|t| !t.archived && !t.pinned).filter(matches).collect();
        let archived: Vec<&ThreadSummary> = self.threads.iter().filter(|t| t.archived).filter(matches).collect();
        let total_matches = pinned.len() + regular.len() + archived.len();

        let skel_alpha = 0.35 + 0.35 * (self.anim_epoch.elapsed().as_secs_f32() * 3.8).sin().abs();
        let mut threads_col = div().flex().flex_col().gap_0p5();

        if !self.initial_sync_done {
            for (i, w) in [(0, 148.0), (1, 184.0), (2, 126.0)] {
                threads_col = threads_col.child(
                    div()
                        .id(SharedString::from(format!("sidebar-skel-{i}")))
                        .px_2()
                        .py_2()
                        .child(div().h(px(10.0)).w(px(w)).rounded_full().opacity(skel_alpha).bg(rgb(0x1e222e))),
                );
            }
        } else if self.sidebar_view_mode == SidebarViewMode::Settled {
            // T3-style flat Settled view: NOT grouped by project.
            // Section 1: Working (collapsible) -> rich 3-line cards with [DE] project badge + host + mark.
            // Section 2: Settled (collapsible) -> compact 1-line rows with muted [DE] badge + title + relative time.
            let mut working_all: Vec<&ThreadSummary> = Vec::with_capacity(pinned.len() + regular.len());
            working_all.extend(pinned.iter().copied());
            working_all.extend(regular.iter().copied());

            if working_all.is_empty() && archived.is_empty() {
                threads_col = threads_col.child(
                    div()
                        .px_2p5()
                        .py_3()
                        .text_xs()
                        .text_color(rgb(0x525866))
                        .child(if searching { "No matching sessions" } else { "No sessions yet" }),
                );
            } else {
                if !working_all.is_empty() {
                    let w_collapsed = !searching && self.working_section_collapsed;
                    threads_col = threads_col.child(
                        Self::render_collapsible_section_header("toggle-working-section", "Working", working_all.len(), w_collapsed)
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                this.working_section_collapsed = !this.working_section_collapsed;
                                cx.notify();
                            })),
                    );
                    if !w_collapsed {
                        let limit = if searching { working_all.len() } else { self.working_visible_limit };
                        let mut cards = div().flex().flex_col().gap_1().pt_0p5();
                        for t in working_all.iter().take(limit) {
                            cards = cards.child(self.render_working_card(t, cx));
                        }
                        threads_col = threads_col.child(cards);
                        if working_all.len() > limit {
                            threads_col = threads_col.child(
                                Self::render_show_more_btn("working-show-more", working_all.len() - limit)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.working_visible_limit += 25;
                                        cx.notify();
                                    })),
                            );
                        }
                    }
                }

                if !archived.is_empty() {
                    let s_collapsed = !searching && self.settled_section_collapsed;
                    threads_col = threads_col.child(
                        Self::render_collapsible_section_header("toggle-settled-section", "Settled", archived.len(), s_collapsed)
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                this.settled_section_collapsed = !this.settled_section_collapsed;
                                cx.notify();
                            })),
                    );
                    if !s_collapsed {
                        let limit = if searching { archived.len() } else { self.settled_visible_limit };
                        for t in archived.iter().take(limit) {
                            threads_col = threads_col.child(self.render_thread_row(t, true, cx));
                        }
                        if archived.len() > limit {
                            threads_col = threads_col.child(
                                Self::render_show_more_btn("settled-show-more", archived.len() - limit)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.settled_visible_limit += 25;
                                        cx.notify();
                                    })),
                            );
                        }
                    }
                }
            }
        } else {
            // Projects view: grouped under collapsible project folders + No Project + Archived.
            if !pinned.is_empty() {
                threads_col = threads_col.child(
                    div().px_2().pt_1().pb_0p5().text_size(px(10.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(0x6b7280)).child("PINNED"),
                );
                for t in &pinned {
                    threads_col = threads_col.child(self.render_thread_row(t, true, cx));
                }
                threads_col = threads_col.child(div().h(px(6.0)));
            }

            let mut seen_paths = HashSet::new();
            let mut shown_any = false;
            for proj in &self.runtime_settings.projects {
                seen_paths.insert(proj.path.clone());
                let group: Vec<&ThreadSummary> = regular
                    .iter()
                    .copied()
                    .filter(|t| t.worktree.as_deref() == Some(proj.path.as_str()))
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
                    0x60a5fa,
                    proj.name.clone(),
                    0xd1d5db,
                    collapsed,
                    proj.id.clone(),
                    Some(proj.id.clone()),
                    cx,
                ));
                if !collapsed {
                    if group.is_empty() {
                        threads_col = threads_col.child(div().pl_6().py_1().text_size(px(11.0)).text_color(rgb(0x4b5262)).child("No sessions"));
                    } else {
                        for t in group {
                            threads_col = threads_col.child(div().pl_3().child(self.render_thread_row(t, false, cx)));
                        }
                    }
                }
            }

            let orphans: Vec<&ThreadSummary> = regular
                .iter()
                .copied()
                .filter(|t| t.worktree.as_deref().map(str::trim).is_some_and(|w| !w.is_empty() && !seen_paths.contains(w)))
                .collect();
            if !orphans.is_empty() {
                shown_any = true;
                threads_col = threads_col.child(
                    div().mt_1p5().px_2().py_1().text_size(px(10.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(0x6b7280)).child("OTHER FOLDERS"),
                );
                for t in orphans {
                    threads_col = threads_col.child(div().pl_3().child(self.render_thread_row(t, true, cx)));
                }
            }

            let no_proj: Vec<&ThreadSummary> = regular
                .iter()
                .copied()
                .filter(|t| t.worktree.as_deref().map(str::trim).unwrap_or("").is_empty())
                .collect();
            if !searching || !no_proj.is_empty() {
                shown_any = true;
                let np_key = "__no_project__".to_string();
                let collapsed = !searching && self.collapsed_projects.contains(&np_key);
                threads_col = threads_col.child(self.render_project_group_header(
                    "grp-hdr-no-project".into(),
                    "grp-new-no-project".into(),
                    Icon::MessageSquare,
                    0x8b92a5,
                    "No Project".into(),
                    0x9ca3af,
                    collapsed,
                    np_key,
                    None,
                    cx,
                ));
                if !collapsed {
                    for t in no_proj {
                        threads_col = threads_col.child(div().pl_3().child(self.render_thread_row(t, false, cx)));
                    }
                }
            }
            if searching && !shown_any && pinned.is_empty() && archived.is_empty() {
                threads_col = threads_col.child(div().px_2p5().py_3().text_xs().text_color(rgb(0x525866)).child("No matching sessions"));
            }

            if !archived.is_empty() {
                let s_collapsed = !searching && !self.show_archived;
                threads_col = threads_col.child(
                    Self::render_collapsible_section_header("toggle-archived-section", "Settled", archived.len(), s_collapsed)
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                            this.show_archived = !this.show_archived;
                            cx.notify();
                        })),
                );
                if !s_collapsed {
                    let limit = if searching { archived.len() } else { self.settled_visible_limit };
                    for t in archived.iter().take(limit) {
                        threads_col = threads_col.child(self.render_thread_row(t, true, cx));
                    }
                    if archived.len() > limit {
                        threads_col = threads_col.child(
                            Self::render_show_more_btn("proj-settled-show-more", archived.len() - limit)
                                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                    this.settled_visible_limit += 25;
                                    cx.notify();
                                })),
                        );
                    }
                }
            }
        }

        let status_color = if self.daemon_online { 0x10b981 } else { 0xf59e0b };

        div()
            .w(px(self.sidebar_width_px))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(0x0c0d11))
            .border_r_1()
            .border_color(rgb(0x1c1e26))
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
                        icon_btn("sidebar-collapse-btn", 26.0)
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.set_sidebar_open(false, cx)))
                            .child(icon(Icon::PanelLeft, 15.0, 0x8b92a5)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_3p5()
                    .pb_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::DiveMark, 17.0, 0x38bdf8))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf3f4f6)).child("Dive")),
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
                            .bg(if searching { rgb(0x161923) } else { rgba(0x00000000) })
                            .hover(|s| s.bg(rgb(0x151821)))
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
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.focus_session_search(w, cx)))
                                    .child(icon(Icon::Search, 14.5, if searching { 0xd1d5db } else { 0x8b92a5 })),
                            )
                            .child(div().flex_1().min_w_0().child(self.sidebar_search_input.clone()))
                            .when(searching, |el| {
                                el.child(
                                    icon_btn("sidebar-search-clear", 18.0)
                                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                                            cx.stop_propagation();
                                            this.clear_sidebar_search(w, cx);
                                        }))
                                        .child(icon(Icon::X, 11.5, 0x8b92a5)),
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
                                icon_btn("sidebar-add-project", 28.0)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.open_add_project_picker(cx)))
                                    .child(icon(Icon::Folder, 15.0, 0x8b92a5)),
                            )
                            .child(
                                icon_btn("header-new-thread", 28.0)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                                        this.create_new_thread(cx);
                                        this.focus_prompt(w, cx);
                                    }))
                                    .child(icon(Icon::SquarePen, 15.0, 0x8b92a5)),
                            ),
                    ),
            )
            .when(searching || self.sidebar_view_mode == SidebarViewMode::Projects, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_3p5()
                        .pb_1()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0x6b7280))
                        .child(if searching {
                            format!("Search Results ({total_matches})")
                        } else {
                            "Projects".into()
                        }),
                )
            })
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
                    .border_color(rgb(0x181a22))
                    .child(
                        div()
                            .id("sidebar-settings-btn")
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if is_settings { rgb(0x1b1e28) } else { rgba(0x00000000) })
                            .hover(|s| s.bg(rgb(0x161922)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                let next = this.settings_open.is_none().then_some(SettingsTab::General);
                                this.set_settings_open(next, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(icon(Icon::Settings, 14.0, if is_settings { 0xf3f4f6 } else { 0x8b92a5 }))
                                    .child(div().text_xs().text_color(if is_settings { rgb(0xf3f4f6) } else { rgb(0x9ca3af) }).child("Settings")),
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
                                                .bg(rgb(0x78350f))
                                                .text_size(px(10.0))
                                                .text_color(rgb(0xfde68a))
                                                .child(format!("{pending_approvals}")),
                                        )
                                    })
                                    .child(div().size(px(6.5)).rounded_full().bg(rgb(status_color))),
                            ),
                    ),
            )
    }
}

use super::helpers::*;
use super::ui_kit::icon_btn;
use super::*;
use crate::icons::{Icon, icon, icon_rotated};
use crate::markdown::{render_markdown, shimmer_text};
use chrono::{DateTime, Utc};
use dive_proto::{ImageAttachment, ReasoningEffort, SandboxMode, ThreadEvent, ToolCall, ToolResult, WhaleId};
use gpui::{Context, FontWeight, MouseButton, ObjectFit, SharedString, div, img, prelude::*, px, rgb, rgba};
use std::collections::HashSet;
use std::time::Duration;

impl DiveApp {
    pub(super) fn render_workspace_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_title_raw = self
            .active_thread
            .and_then(|id| self.threads.iter().find(|t| t.id == id))
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "New Session".into());
        let session_project_label = self.active_session_project_label();
        let in_no_project = session_project_label.is_none();
        let (active_title, title_caret, title_typing) = self
            .active_thread
            .map_or((active_title_raw.clone(), false, false), |tid| {
                self.rendered_title(tid, &active_title_raw)
            });
        let title_gen = self.active_thread.is_some() && self.generating_title == self.active_thread;
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let topbar_pl = 80.0 - 60.0 * (self.sidebar_width_px / SIDEBAR_FULL_WIDTH).clamp(0.0, 1.0);

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(0x111217))
            .child(self.render_topbar(topbar_pl, in_no_project, session_project_label, title_gen, pulse, active_title, title_caret, title_typing, cx))
            .when_some(self.renaming_thread, |el, _| el.child(self.render_rename_bar(cx)))
            .when_some(self.toast.clone(), |el, (msg, is_err)| el.child(self.render_toast_banner(msg, is_err, cx)))
            .child(self.render_conversation_column(cx))
            .child(self.render_composer(in_no_project, cx))
            .when(self.terminal_open, |el| el.child(self.render_bottom_terminal_panel(cx)))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_topbar(
        &self,
        topbar_pl: f32,
        in_no_project: bool,
        project_label: Option<String>,
        title_gen: bool,
        pulse: f32,
        active_title: String,
        title_caret: bool,
        title_typing: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .h(px(44.0))
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .pl(px(topbar_pl))
            .pr_4()
            .border_b_1()
            .border_color(rgb(0x1b1d25))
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
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_2()
                    .when(!self.sidebar_open, |el| {
                        el.child(
                            icon_btn("topbar-expand-sidebar", 26.0)
                                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.set_sidebar_open(true, cx)))
                                .child(icon(Icon::PanelLeft, 15.0, 0x8b92a5)),
                        )
                        .child(
                            icon_btn("topbar-new-thread", 26.0)
                                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.create_new_thread(cx)))
                                .child(icon(Icon::SquarePen, 15.0, 0x8b92a5)),
                        )
                    })
                    .child(
                        div()
                            .id("topbar-project-chip")
                            .flex_shrink_0()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x1b1e29)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(if in_no_project { rgb(0x8b92a5) } else { rgb(0x9ca3af) })
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.toggle_project_menu(cx)))
                            .child(icon(
                                if in_no_project { Icon::MessageSquare } else { Icon::Folder },
                                12.5,
                                if in_no_project { 0x6b7280 } else { 0x60a5fa },
                            ))
                            .child(project_label.unwrap_or_else(|| "No Project".into())),
                    )
                    .child(div().flex_shrink_0().text_xs().text_color(rgb(0x3f4654)).child("/"))
                    .when(title_gen, |el| el.child(div().flex_shrink_0().opacity(pulse).child(icon(Icon::Sparkles, 13.0, 0x38bdf8))))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if title_caret && title_typing { rgb(0xe0f2fe) } else { rgb(0xf3f4f6) })
                            .child(active_title),
                    )
                    .when(title_caret, |el| el.child(div().flex_shrink_0().w(px(1.5)).h(px(14.0)).rounded_full().bg(rgb(0x38bdf8)))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_shrink_0()
                    .gap_1()
                    .child({
                        let can_dock = self.workspace_card_can_dock();
                        let card_active = if can_dock {
                            self.workspace_card_pinned
                        } else {
                            self.workspace_card_popover_open
                        };
                        icon_btn("topbar-toggle-workspace-card", 28.0)
                            .bg(if card_active { rgb(0x232736) } else { rgba(0x00000000) })
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                this.thread_menu = None;
                                this.composer_popover = None;
                                this.project_menu_open = false;
                                if this.workspace_card_can_dock() {
                                    this.workspace_card_pinned = !this.workspace_card_pinned;
                                    this.workspace_card_popover_open = false;
                                } else {
                                    this.workspace_card_popover_open = !this.workspace_card_popover_open;
                                }
                                if this.workspace_card_pinned || this.workspace_card_popover_open {
                                    this.refresh_workspace_info(cx);
                                }
                                cx.notify();
                            }))
                            .child(icon(Icon::WorkspaceCard, 15.0, if card_active { 0xf3f4f6 } else { 0x8b92a5 }))
                    })
                    .child(
                        icon_btn("topbar-toggle-terminal", 28.0)
                            .bg(if self.terminal_open { rgb(0x232736) } else { rgba(0x00000000) })
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.toggle_terminal(w, cx)))
                            .child(icon(Icon::PanelBottom, 15.0, if self.terminal_open { 0xf3f4f6 } else { 0x8b92a5 })),
                    )
                    .child(
                        icon_btn("topbar-toggle-side-panel", 28.0)
                            .bg(if self.side_panel_open { rgb(0x232736) } else { rgba(0x00000000) })
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.toggle_side_panel(cx)))
                            .child(icon(Icon::PanelRight, 15.0, if self.side_panel_open { 0xf3f4f6 } else { 0x8b92a5 })),
                    ),
            )
    }

    fn render_rename_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_shrink_0()
            .mx_6()
            .mt_3()
            .px_3()
            .py_1p5()
            .rounded_lg()
            .bg(rgb(0x161820))
            .border_1()
            .border_color(rgb(0x2c3244))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(icon(Icon::Pencil, 13.0, 0x9ca3af))
            .child(self.rename_input.clone())
            .child(
                icon_btn("rename-save-btn", 26.0)
                    .bg(rgb(0x2563eb))
                    .hover(|s| s.bg(rgb(0x3b82f6)))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                        let t = this.rename_input.read(cx).text();
                        this.commit_rename(t, w, cx);
                    }))
                    .child(icon(Icon::Check, 14.0, 0xffffff)),
            )
            .child(
                icon_btn("rename-cancel-btn", 26.0)
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                        this.renaming_thread = None;
                        this.focus_prompt(w, cx);
                        cx.notify();
                    }))
                    .child(icon(Icon::X, 14.0, 0x9ca3af)),
            )
    }

    fn render_toast_banner(&self, msg: SharedString, is_err: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let fade_in = anim_progress(self.toast_shown_at, 130.0);
        let fade_out = if !is_err {
            match self.toast_shown_at {
                Some(t) if t.elapsed() >= Duration::from_millis(2950) => {
                    ((3300.0 - t.elapsed().as_secs_f32() * 1000.0).max(0.0) / 350.0).clamp(0.0, 1.0)
                }
                _ => 1.0,
            }
        } else {
            1.0
        };
        div()
            .flex_shrink_0()
            .min_w_0()
            .overflow_hidden()
            .mx_6()
            .mt_3()
            .px_3p5()
            .py_2()
            .rounded_lg()
            .opacity(fade_in * fade_out)
            .bg(if is_err { rgb(0x271418) } else { rgb(0x141e2e) })
            .border_1()
            .border_color(if is_err { rgba(0xef444455) } else { rgba(0x3b82f644) })
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(div().flex_1().min_w_0().text_xs().text_color(if is_err { rgb(0xfca5a5) } else { rgb(0xbfdbfe) }).child(msg))
            .child(
                icon_btn("dismiss-toast", 20.0)
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                        this.toast = None;
                        cx.notify();
                    }))
                    .child(icon(Icon::X, 12.0, 0x9ca3af)),
            )
    }

    fn render_composer(&self, in_no_project: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let active_model = self.runtime_settings.active_model.clone();
        let effort = self.runtime_settings.reasoning_effort;
        let sandbox = self.runtime_settings.sandbox_mode;
        let (sb_icon, sb_icon_col, sb_text_col) = match sandbox {
            SandboxMode::ReadOnly => (Icon::Eye, 0x60a5fa, 0x93c5fd),
            SandboxMode::WorktreeOnly => (Icon::Shield, 0x34d399, 0x9ca3af),
            SandboxMode::FullAccess => (Icon::AlertTriangle, 0xf59e0b, 0xfbbf24),
        };
        let brand_color = provider_brand_color(self.active_provider());

        div()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .px_6()
            .pb_5()
            .pt_2()
            .child(
                div()
                    .mx_auto()
                    .w_full()
                    .max_w(px(780.0))
                    .min_w_0()
                    .overflow_hidden()
                    .rounded_xl()
                    .bg(rgb(0x161820))
                    .border_1()
                    .border_color(rgb(0x252836))
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .when(!self.pending_images.is_empty(), |el| {
                        let mut tray = div().flex().flex_row().flex_wrap().gap_2();
                        for p in &self.pending_images {
                            let pid = p.id;
                            let preview = p.preview.clone();
                            let p_zoom = p.preview.clone();
                            let l_zoom = p.attachment.filename.clone();
                            let label = l_zoom.clone().unwrap_or_else(|| "image".into());
                            tray = tray.child(
                                div()
                                    .relative()
                                    .size(px(62.0))
                                    .rounded_lg()
                                    .overflow_hidden()
                                    .bg(rgb(0x101218))
                                    .border_1()
                                    .border_color(rgb(0x2a2f42))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("pending-img-zoom-{pid}")))
                                            .size_full()
                                            .cursor_pointer()
                                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                                this.lightbox_image = Some((p_zoom.clone(), l_zoom.clone()));
                                                cx.notify();
                                            }))
                                            .child(img(preview).size_full().object_fit(ObjectFit::Cover)),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("pending-img-rm-{pid}")))
                                            .absolute()
                                            .top(px(3.0))
                                            .right(px(3.0))
                                            .size(px(18.0))
                                            .rounded_full()
                                            .bg(rgba(0x0b0d12d8))
                                            .hover(|s| s.bg(rgb(0xef4444)))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.remove_pending_image(pid, cx);
                                            }))
                                            .child(icon(Icon::X, 10.5, 0xf3f4f6)),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .bottom_0()
                                            .left_0()
                                            .right_0()
                                            .px_1()
                                            .py_0p5()
                                            .bg(rgba(0x090b10c8))
                                            .truncate()
                                            .text_size(px(9.0))
                                            .text_color(rgb(0xd1d5db))
                                            .child(label),
                                    ),
                            );
                        }
                        el.child(tray)
                    })
                    .child(self.prompt_input.clone())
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
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .id("composer-attach-image-btn")
                                            .flex_shrink_0()
                                            .h(px(28.0))
                                            .px_2()
                                            .rounded_lg()
                                            .bg(if !self.pending_images.is_empty() { rgb(0x1f2638) } else { rgba(0x00000000) })
                                            .hover(|s| s.bg(rgb(0x222634)))
                                            .cursor_pointer()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_center()
                                            .gap_1()
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.open_image_picker(cx)))
                                            .child(icon(Icon::Paperclip, 15.0, if !self.pending_images.is_empty() { 0x60a5fa } else { 0x8b92a5 }))
                                            .when(!self.pending_images.is_empty(), |el| {
                                                el.child(div().text_size(px(11.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(0x93c5fd)).child(format!("{}", self.pending_images.len())))
                                            }),
                                    )
                                    .child(if in_no_project {
                                        div()
                                            .id("composer-no-project-pill")
                                            .flex_shrink_0()
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .hover(|s| s.bg(rgb(0x1f222e)))
                                            .cursor_pointer()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .text_xs()
                                            .text_color(rgb(0x6b7280))
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.toggle_project_menu(cx)))
                                            .child(icon(Icon::MessageSquare, 12.5, 0x6b7280))
                                            .child("No Project")
                                            .into_any_element()
                                    } else {
                                        let full = sandbox == SandboxMode::FullAccess;
                                        div()
                                            .id("composer-sandbox-picker")
                                            .flex_shrink_0()
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .bg(if full {
                                                rgb(0x2b1d0e)
                                            } else if self.composer_popover == Some(ComposerPopover::Sandbox) {
                                                rgb(0x222634)
                                            } else {
                                                rgba(0x00000000)
                                            })
                                            .hover(move |s| s.bg(if full { rgb(0x362411) } else { rgb(0x1f222e) }))
                                            .cursor_pointer()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .text_xs()
                                            .font_weight(if full { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                                            .text_color(rgb(sb_text_col))
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.toggle_composer_popover(ComposerPopover::Sandbox, cx)))
                                            .child(icon(sb_icon, 13.0, sb_icon_col))
                                            .child(sandbox.label())
                                            .into_any_element()
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_shrink_0()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("composer-model-picker")
                                            .flex_shrink_0()
                                            .px_2p5()
                                            .py_1()
                                            .rounded_lg()
                                            .bg(if self.composer_popover == Some(ComposerPopover::ProviderModel) { rgb(0x222634) } else { rgba(0x00000000) })
                                            .hover(|s| s.bg(rgb(0x1f222e)))
                                            .cursor_pointer()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.toggle_composer_popover(ComposerPopover::ProviderModel, cx)))
                                            .child(icon(Icon::DiveMark, 14.5, brand_color))
                                            .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xf3f4f6)).child(active_model))
                                            .child(div().text_xs().text_color(if effort == ReasoningEffort::Off { rgb(0x525866) } else { rgb(0x8b92a5) }).child(effort.label())),
                                    )
                                    .child(
                                        div()
                                            .id("composer-send-btn")
                                            .flex_shrink_0()
                                            .size(px(30.0))
                                            .rounded_full()
                                            .bg(if self.sending_prompt { rgb(0xef4444) } else { rgb(0x2563eb) })
                                            .hover(|s| s.bg(if self.sending_prompt { rgb(0xdc2626) } else { rgb(0x3b82f6) }))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                                                if this.sending_prompt {
                                                    this.cancel_active_turn(cx);
                                                } else {
                                                    let text = this.prompt_input.read(cx).text();
                                                    this.handle_prompt_submit(text, w, cx);
                                                }
                                            }))
                                            .child(if self.sending_prompt {
                                                icon(Icon::Square, 11.0, 0xffffff)
                                            } else {
                                                icon(Icon::ArrowUp, 15.0, 0xffffff)
                                            }),
                                    ),
                            ),
                    ),
            )
    }

    fn render_conversation_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let row_gap = if self.message_style == MessageStyle::Subtle { px(12.0) } else { px(18.0) };
        let mut scroll_col = div()
            .id("workspace-scroll")
            .track_scroll(&self.scroll_handle)
            .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .px_10()
            .py_6()
            .flex()
            .flex_col()
            .items_center()
            .gap(row_gap);

        let is_loading = self.active_thread.is_some() && self.loading_thread == self.active_thread;
        let mut nav_turns: Vec<(usize, usize, String)> = Vec::new();
        let mut rendered_count = 0usize;

        if is_loading {
            let spin = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
            let pulse = 0.35 + 0.35 * (self.anim_epoch.elapsed().as_secs_f32() * 3.8).sin().abs();
            scroll_col = scroll_col.child(
                div()
                    .w_full()
                    .max_w(px(780.0))
                    .min_w_0()
                    .pt_4()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(rgb(0x8b92a5))
                            .child(icon_rotated(Icon::Loader, 13.5, 0x60a5fa, spin))
                            .child("Loading session..."),
                    )
                    .child(
                        div()
                            .w_full()
                            .p_3p5()
                            .rounded_lg()
                            .bg(rgb(0x161820))
                            .opacity(pulse)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().h(px(10.0)).w(px(260.0)).rounded_full().bg(rgb(0x252938)))
                            .child(div().h(px(10.0)).w(px(180.0)).rounded_full().bg(rgb(0x212533))),
                    )
                    .child(
                        div()
                            .w_full()
                            .px_1()
                            .opacity(pulse)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().h(px(10.0)).w(px(460.0)).rounded_full().bg(rgb(0x1f2330)))
                            .child(div().h(px(10.0)).w(px(390.0)).rounded_full().bg(rgb(0x1c202c))),
                    ),
            );
        } else if self.events.is_empty() && self.streaming.is_none() {
            if self.active_thread.is_none() {
                let proj_label = self.active_project().map(|p| p.name.clone());
                let is_no_proj = proj_label.is_none();
                scroll_col = scroll_col.child(
                    div()
                        .mt_24()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(icon(Icon::DiveMark, 30.0, 0x38bdf8))
                        .child(div().text_lg().font_weight(FontWeight::MEDIUM).text_color(rgb(0xe5e7eb)).child("What are you working on?"))
                        .child(
                            div()
                                .id("empty-project-badge")
                                .mt_1()
                                .px_2p5()
                                .py_1()
                                .rounded_full()
                                .bg(rgb(0x161820))
                                .border_1()
                                .border_color(rgb(0x232634))
                                .hover(|s| s.bg(rgb(0x1d202b)))
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(0x9ca3af))
                                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.toggle_project_menu(cx)))
                                .child(icon(if is_no_proj { Icon::MessageSquare } else { Icon::Folder }, 12.5, if is_no_proj { 0x8b92a5 } else { 0x60a5fa }))
                                .child(proj_label.unwrap_or_else(|| "No Project".into()))
                                .child(icon(Icon::ChevronDown, 11.0, 0x6b7280)),
                        ),
                );
            } else {
                scroll_col = scroll_col.child(
                    div()
                        .mt_20()
                        .w_full()
                        .max_w(px(780.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(div().text_sm().text_color(rgb(0x6b7280)).child("No messages in this session yet.")),
                );
            }
        } else {
            struct GroupedTool<'a> {
                ev_idx: usize,
                call: &'a ToolCall,
                result: Option<&'a ToolResult>,
            }
            enum FeedItem<'a> {
                Single(usize, &'a ThreadEvent),
                ToolGroup {
                    key_idx: usize,
                    calls: Vec<GroupedTool<'a>>,
                    briefs: Vec<String>,
                    fallback_brief: Option<String>,
                },
            }

            let mut feed: Vec<FeedItem<'_>> = Vec::new();
            for (idx, ev) in self.events.iter().enumerate() {
                match ev {
                    ThreadEvent::ToolInvoked {
                        call,
                        brief,
                        reasoning_content,
                        ..
                    } => {
                        if !matches!(feed.last(), Some(FeedItem::ToolGroup { .. })) {
                            feed.push(FeedItem::ToolGroup {
                                key_idx: idx,
                                calls: Vec::new(),
                                briefs: Vec::new(),
                                fallback_brief: None,
                            });
                        }
                        if let Some(FeedItem::ToolGroup {
                            calls,
                            briefs,
                            fallback_brief,
                            ..
                        }) = feed.last_mut()
                        {
                            if let Some(b) = brief.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                briefs.push(b.to_string());
                            } else if let Some(rc) = reasoning_content.as_deref() {
                                if let Some(snip) = extract_brief_snippet(rc, 120) {
                                    *fallback_brief = Some(snip);
                                }
                            }
                            calls.push(GroupedTool {
                                ev_idx: idx,
                                call,
                                result: None,
                            });
                        }
                    }
                    ThreadEvent::ToolCompleted { result, .. } => {
                        if let Some(FeedItem::ToolGroup { calls, .. }) = feed.last_mut() {
                            if let Some(slot) = calls
                                .iter_mut()
                                .rev()
                                .find(|c| c.call.id == result.tool_call_id && c.result.is_none())
                            {
                                slot.result = Some(result);
                                continue;
                            }
                        }
                        feed.push(FeedItem::Single(idx, ev));
                    }
                    _ => feed.push(FeedItem::Single(idx, ev)),
                }
            }

            for item in feed {
                match item {
                    FeedItem::Single(idx, ev) => {
                        if let ThreadEvent::UserMessage { content, images, .. } = ev {
                            let turn_num = nav_turns.len();
                            let label = if !content.trim().is_empty() {
                                let line = content.lines().next().unwrap_or("").trim();
                                let mut s: String = line.chars().take(46).collect();
                                if line.chars().count() > 46 {
                                    s.push('…');
                                }
                                s
                            } else if !images.is_empty() {
                                format!(
                                    "[{} image{}]",
                                    images.len(),
                                    if images.len() == 1 { "" } else { "s" }
                                )
                            } else {
                                "Message".into()
                            };
                            nav_turns.push((rendered_count, turn_num, label));
                        }
                        scroll_col = scroll_col.child(
                            div()
                                .w_full()
                                .max_w(px(780.0))
                                .min_w_0()
                                .flex_shrink_0()
                                .child(self.render_event(idx, ev, cx)),
                        );
                        rendered_count += 1;
                    }
                    FeedItem::ToolGroup {
                        key_idx,
                        calls,
                        briefs,
                        fallback_brief,
                    } => {
                        let pairs: Vec<(usize, &ToolCall, Option<&ToolResult>)> = calls
                            .into_iter()
                            .map(|c| (c.ev_idx, c.call, c.result))
                            .collect();
                        scroll_col = scroll_col.child(
                            div()
                                .w_full()
                                .max_w(px(780.0))
                                .min_w_0()
                                .flex_shrink_0()
                                .child(self.render_tool_group(
                                    key_idx,
                                    &pairs,
                                    &briefs,
                                    fallback_brief.as_deref(),
                                    cx,
                                )),
                        );
                        rendered_count += 1;
                    }
                }
            }
            if let Some(stream) = &self.streaming {
                scroll_col = scroll_col.child(
                    div().w_full().max_w(px(780.0)).min_w_0().flex_shrink_0().child(self.render_streaming_block(stream, cx)),
                );
                rendered_count += 1;
            } else if self.sending_prompt {
                let spin = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
                scroll_col = scroll_col.child(
                    div()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex_shrink_0()
                        .px_1()
                        .py_1()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon_rotated(Icon::Loader, 13.0, 0x60a5fa, spin))
                        .child(div().text_xs().text_color(rgb(0x9ca3af)).child("Thinking...")),
                );
                rendered_count += 1;
            }
        }

        let minimap = self.render_turn_minimap(&nav_turns, rendered_count, cx);
        let dock_card = self.workspace_card_can_dock() && self.workspace_card_pinned;
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(scroll_col)
            .when(dock_card, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(14.0))
                        .right(px(30.0))
                        .child(self.render_workspace_info_card(cx)),
                )
            })
            .when_some(minimap, |el, rail| el.child(rail))
    }

    fn render_turn_minimap(
        &self,
        nav_turns: &[(usize, usize, String)],
        rendered_total: usize,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if nav_turns.is_empty() {
            return None;
        }
        let vp = self.scroll_handle.bounds();
        let offset = self.scroll_handle.offset();
        let mut active_set = HashSet::new();
        if vp.size.height > px(1.0) {
            for (i, (ev_idx, turn_idx, _)) in nav_turns.iter().enumerate() {
                let next_ev = nav_turns
                    .get(i + 1)
                    .map(|(n, _, _)| *n)
                    .unwrap_or(rendered_total);
                if let Some(start_b) = self.scroll_handle.bounds_for_item(*ev_idx) {
                    let end_y = self
                        .scroll_handle
                        .bounds_for_item(next_ev.saturating_sub(1))
                        .map_or_else(|| start_b.bottom(), |b| b.bottom());
                    if end_y + offset.y >= vp.top() && start_b.top() + offset.y <= vp.bottom() {
                        active_set.insert(*turn_idx);
                    }
                }
            }
        }
        if active_set.is_empty() {
            active_set.insert(self.last_jumped_turn.filter(|&t| t < nav_turns.len()).unwrap_or(nav_turns.len() - 1));
        }

        let hovered_preview = self.hovered_nav_turn.and_then(|ht| {
            nav_turns.iter().find(|(_, t, _)| *t == ht).map(|(_, t, l)| (*t, l.clone()))
        });

        let mut ticks = div().flex().flex_col().items_start().gap(px(4.0));
        for &(ev_idx, turn_idx, _) in nav_turns {
            let hovered = self.hovered_nav_turn == Some(turn_idx);
            let active = active_set.contains(&turn_idx);
            let col = if hovered {
                rgb(0xf3f4f6)
            } else if active {
                rgb(0xb4b8c2)
            } else {
                rgb(0x454852)
            };
            ticks = ticks.child(
                div()
                    .id(SharedString::from(format!("turn-nav-tick-{turn_idx}")))
                    .px_1p5()
                    .py(px(3.0))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_start()
                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                        if *hovering {
                            this.hovered_nav_turn = Some(turn_idx);
                        } else if this.hovered_nav_turn == Some(turn_idx) {
                            this.hovered_nav_turn = None;
                        }
                        cx.notify();
                    }))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.jump_to_event_index(ev_idx, turn_idx, cx)))
                    .child(div().w(if hovered { px(18.0) } else { px(14.0) }).h(px(3.0)).rounded(px(1.5)).bg(col)),
            );
        }

        Some(
            div()
                .absolute()
                .left(px(10.0))
                .top_0()
                .bottom_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(ticks)
                .when_some(hovered_preview, |el, (turn_idx, label)| {
                    el.child(
                        div()
                            .max_w(px(210.0))
                            .px_2p5()
                            .py_1p5()
                            .rounded_lg()
                            .bg(rgb(0x161820))
                            .border_1()
                            .border_color(rgba(0xffffff1a))
                            .shadow_lg()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(div().flex_shrink_0().text_size(px(10.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(0x60a5fa)).child(format!("#{}", turn_idx + 1)))
                            .child(div().min_w_0().truncate().text_size(px(11.0)).text_color(rgb(0xd1d5db)).child(label)),
                    )
                }),
        )
    }

    fn tool_action_icon(name: &str) -> Icon {
        match name {
            "read_file" => Icon::Eye,
            "write_file" => Icon::Pencil,
            "search_text" => Icon::Search,
            "list_dir" | "find_files" => Icon::Folder,
            "run_command" => Icon::Terminal,
            _ => Icon::Hammer,
        }
    }

    fn render_tool_group(
        &self,
        key_idx: usize,
        items: &[(usize, &ToolCall, Option<&ToolResult>)],
        briefs: &[String],
        fallback_brief: Option<&str>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let expanded = self.is_item_expanded(key_idx);
        let (summary, failed) =
            summarize_tool_calls(items.iter().map(|&(_, call, res)| (call, res)));
        let inline_brief = briefs
            .last()
            .map(|s| clip_one_line(s, 120))
            .or_else(|| fallback_brief.map(|s| clip_one_line(s, 120)));

        let mut col = div().w_full().min_w_0().px_1().flex().flex_col().gap_1p5();

        // Single-line T3-style summary row: [▸] [🔨] Ran 5 commands and read 2 files [· N failed] [· brief…]
        col = col.child(
            div()
                .id(SharedString::from(format!("tool-group-{key_idx}")))
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| this.toggle_item_expanded(key_idx, cx)),
                )
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_xs()
                .whitespace_nowrap()
                .text_color(rgb(0x8b92a5))
                .hover(|s| s.text_color(rgb(0xd1d5db)))
                .child(icon(
                    if expanded { Icon::ChevronDown } else { Icon::ChevronRight },
                    12.0,
                    0x6b7280,
                ))
                .child(icon(Icon::Hammer, 12.5, 0x6b7280))
                .child(div().flex_shrink_0().whitespace_nowrap().child(summary))
                .when(failed > 0, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_color(rgb(0xf87171))
                            .child(format!("· {failed} failed")),
                    )
                })
                .when_some(inline_brief, |el, brief_text| {
                    el.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .whitespace_nowrap()
                            .text_color(rgb(0x6b7280))
                            .child(format!("· {brief_text}")),
                    )
                }),
        );

        if expanded {
            let mut list = div()
                .w_full()
                .min_w_0()
                .pl_3()
                .ml_1p5()
                .border_l_1()
                .border_color(rgb(0x242735))
                .flex()
                .flex_col()
                .gap_1();
            if briefs.len() > 1 {
                for b in briefs {
                    list = list.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(rgb(0x7c8496))
                            .child(icon(Icon::Brain, 11.5, 0x6b7280))
                            .child(div().flex_1().min_w_0().truncate().whitespace_nowrap().child(clip_one_line(b, 140))),
                    );
                }
            }
            for &(ev_idx, call, res) in items {
                let detail_key = 1_000_000 + ev_idx;
                let detail_open = self.is_item_expanded(detail_key);
                let (verb, target) = describe_tool_call(call);
                let is_err = res.is_some_and(|r| r.is_error);
                let act_icon = if is_err { Icon::AlertTriangle } else { Self::tool_action_icon(&call.name) };
                let act_col = if is_err { 0xf87171 } else { 0x6b7280 };
                let mut row_box = div().w_full().min_w_0().flex().flex_col().gap_1();
                row_box = row_box.child(
                    div()
                        .id(SharedString::from(format!("tool-item-{ev_idx}")))
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .py_0p5()
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.toggle_item_expanded(detail_key, cx)
                            }),
                        )
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .whitespace_nowrap()
                        .hover(|s| s.text_color(rgb(0xe5e7eb)))
                        .child(icon(act_icon, 12.0, act_col))
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if is_err { rgb(0xfca5a5) } else { rgb(0x9ca3af) })
                                .child(verb),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .whitespace_nowrap()
                                .text_color(rgb(0x6b7280))
                                .child(target),
                        ),
                );
                if detail_open {
                    let mut detail = div()
                        .w_full()
                        .min_w_0()
                        .pl_3()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x13151d))
                        .border_1()
                        .border_color(if is_err { rgba(0xef444444) } else { rgb(0x222532) })
                        .flex()
                        .flex_col()
                        .gap_1();
                    if !call.arguments_json.trim().is_empty() && call.arguments_json.trim() != "{}" {
                        detail = detail.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(px(11.0))
                                .text_color(rgb(0x7c8496))
                                .child(call.arguments_json.clone()),
                        );
                    }
                    if let Some(r) = res {
                        detail = detail.child(
                            div()
                                .id(SharedString::from(format!("tool-out-{ev_idx}")))
                                .w_full()
                                .min_w_0()
                                .max_h(px(200.0))
                                .overflow_y_scroll()
                                .text_size(px(11.0))
                                .text_color(if r.is_error { rgb(0xfca5a5) } else { rgb(0x9ca3af) })
                                .child(r.output.clone()),
                        );
                    }
                    row_box = row_box.child(detail);
                }
                list = list.child(row_box);
            }
            col = col.child(list);
        }

        col.into_any_element()
    }

    fn render_streaming_block(&self, stream: &ActiveStreamState, cx: &mut Context<Self>) -> impl IntoElement {
        let elapsed_s = stream.started_at.elapsed().as_secs_f32();
        let t = self.anim_epoch.elapsed().as_secs_f32();
        let caret_alpha = 0.25 + 0.75 * (t * 6.0).sin().abs();

        let reasoning_shown = take_chars(&stream.reasoning_full, stream.reasoning_shown_chars);
        let content_shown = take_chars(&stream.content_full, stream.content_shown_chars);
        // Hold short single-line pre-tool narration inline in `text_xs()` so no mismatched font pops mid-work.
        let holding_brief = !content_shown.is_empty()
            && !content_shown.contains('\n')
            && content_shown.chars().count() < 120
            && (!stream.live_tools.is_empty() || self.active_session_project_label().is_some());
        let is_answering = !content_shown.is_empty() && !holding_brief;
        let running_tool = stream.live_tools.iter().rev().find(|lt| lt.result.is_none());
        let completed_tools: Vec<(&ToolCall, Option<&ToolResult>)> = stream
            .live_tools
            .iter()
            .filter(|lt| lt.result.is_some())
            .map(|lt| (&lt.call, lt.result.as_ref()))
            .collect();
        let elapsed_fmt = format_elapsed_compact(elapsed_s);

        let mut col = div().w_full().min_w_0().flex().flex_col().gap_2().px_1();

        if !is_answering {
            // T3-style calm working stack: header + hairline divider + completed summary + brief + shimmering active line.
            col = col.child(
                div()
                    .w_full()
                    .pb_1p5()
                    .border_b_1()
                    .border_color(rgb(0x1d202b))
                    .text_xs()
                    .text_color(rgb(0x7c8496))
                    .child(format!("Working for {elapsed_fmt}")),
            );

            // Completed tools summary line (calm, non-expanding while actively running)
            if !completed_tools.is_empty() {
                let (summary, failed) = summarize_tool_calls(completed_tools.iter().copied());
                let inline_brief = if holding_brief {
                    Some(clip_one_line(&content_shown, 120))
                } else {
                    stream.step_briefs.last().map(|b| clip_one_line(b, 120))
                };
                col = col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .whitespace_nowrap()
                        .text_color(rgb(0x8b92a5))
                        .child(icon(Icon::Hammer, 13.0, 0x6b7280))
                        .child(div().flex_shrink_0().whitespace_nowrap().child(summary))
                        .when(failed > 0, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_color(rgb(0xf87171))
                                    .child(format!("· {failed} failed")),
                            )
                        })
                        .when_some(inline_brief, |el, b| {
                            el.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .whitespace_nowrap()
                                    .text_color(rgb(0x6b7280))
                                    .child(format!("· {b}")),
                            )
                        }),
                );
            }

            // Single-line reasoning / brief headline with Brain icon (T3-style)
            let brain_line = if completed_tools.is_empty() && holding_brief {
                Some(clip_one_line(&content_shown, 120))
            } else {
                extract_brief_snippet(&reasoning_shown, 120)
                    .or_else(|| completed_tools.is_empty().then(|| stream.step_briefs.last().map(|b| clip_one_line(b, 120))).flatten())
            };
            if let Some(line) = brain_line {
                col = col.child(
                    div()
                        .id("live-reasoning-toggle")
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                            if let Some(s) = &mut this.streaming {
                                s.reasoning_expanded = !s.reasoning_expanded;
                            }
                            cx.notify();
                        }))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .text_xs()
                                .whitespace_nowrap()
                                .text_color(rgb(0x8b92a5))
                                .child(icon(Icon::Brain, 13.5, 0x6b7280))
                                .child(div().flex_1().min_w_0().truncate().whitespace_nowrap().child(line)),
                        )
                        .when(stream.reasoning_expanded && !reasoning_shown.is_empty(), |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .pl_3()
                                    .border_l_1()
                                    .border_color(rgb(0x272a38))
                                    .text_xs()
                                    .text_color(rgb(0x9ca3af))
                                    .child(reasoning_shown.clone()),
                            )
                        }),
                );
            }

            // Active shimmering current operation row (`👁 Read crates/...` or `🧠 Thinking`)
            let (act_icon, shimmer_label) = if let Some(rt) = running_tool {
                let (verb, target) = describe_tool_call(&rt.call);
                let label = if target.is_empty() {
                    verb
                } else {
                    clip_one_line(&format!("{verb} {target}"), 84)
                };
                (Self::tool_action_icon(&rt.call.name), label)
            } else {
                (Icon::Brain, "Thinking".to_string())
            };
            col = col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .whitespace_nowrap()
                    .child(icon(act_icon, 13.5, 0x7c8496))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .whitespace_nowrap()
                            .child(shimmer_text(&shimmer_label, t, 0x7a8193, 0xf3f4f6)),
                    ),
            );
        } else {
            // Final answer streaming: compact summary above + dynamic streaming Markdown/LaTeX body.
            if !stream.live_tools.is_empty() {
                let (summary, failed) = summarize_tool_calls(
                    stream.live_tools.iter().map(|lt| (&lt.call, lt.result.as_ref())),
                );
                col = col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .whitespace_nowrap()
                        .text_color(rgb(0x6b7280))
                        .child(icon(Icon::Hammer, 12.5, 0x6b7280))
                        .child(div().flex_shrink_0().whitespace_nowrap().child(summary))
                        .when(failed > 0, |el| {
                            el.child(div().flex_shrink_0().whitespace_nowrap().text_color(rgb(0xf87171)).child(format!("· {failed} failed")))
                        }),
                );
            }
            if !reasoning_shown.is_empty() {
                let expanded = stream.reasoning_expanded;
                col = col.child(
                    div()
                        .id("live-reasoning-toggle")
                        .w_full()
                        .min_w_0()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                            if let Some(s) = &mut this.streaming {
                                s.reasoning_expanded = !s.reasoning_expanded;
                            }
                            cx.notify();
                        }))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(0x6b7280))
                                .hover(|s| s.text_color(rgb(0x9ca3af)))
                                .child(icon(if expanded { Icon::ChevronDown } else { Icon::ChevronRight }, 12.0, 0x6b7280))
                                .child(icon(Icon::Brain, 12.0, 0x6b7280))
                                .child(format!("Thought for {elapsed_fmt}")),
                        )
                        .when(expanded, |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .pl_3()
                                    .border_l_1()
                                    .border_color(rgb(0x272a38))
                                    .text_xs()
                                    .text_color(rgb(0x9ca3af))
                                    .child(reasoning_shown),
                            )
                        }),
                );
            }

            let caret = div().w(px(2.0)).h(px(13.0)).rounded_full().opacity(caret_alpha).bg(rgb(0x60a5fa));
            let md_el = render_markdown("stream-md", &content_shown, cx);
            col = col.child(if self.message_style == MessageStyle::Standard {
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(0x15171f))
                    .border_1()
                    .border_color(rgb(0x222532))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0x9ca3af)).child("Assistant"))
                    .child(md_el)
                    .child(caret)
            } else {
                div().w_full().min_w_0().flex().flex_col().gap_1().child(md_el).child(caret)
            });
        }
        col
    }

    fn is_local_author(&self, author: &WhaleId) -> bool {
        author.0 == "local" || self.profile.as_ref().is_some_and(|p| p.whale_id == *author)
    }

    fn resolve_peer_author(&self, author: &WhaleId) -> (String, u32) {
        if let Some(ev) = self.presence.iter().find(|p| p.profile.whale_id == *author) {
            let col = parse_hex_color(&ev.profile.accent_color).unwrap_or_else(|| peer_accent_from_id(author));
            return (ev.profile.display_name.clone(), col);
        }
        (format!("{}…", author.short()), peer_accent_from_id(author))
    }

    fn render_message_meta_row(
        &self,
        idx: usize,
        content: &str,
        timestamp: DateTime<Utc>,
        align_right: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let just_copied = self.copied_message.is_some_and(|(ci, _)| ci == idx);
        let visible = self.hovered_message == Some(idx) || just_copied;
        let copy_text = content.to_string();

        div()
            .w_full()
            .pt_1()
            .px_1()
            .flex()
            .flex_row()
            .items_center()
            .when(align_right, |el| el.justify_end())
            .when(!align_right, |el| el.justify_start())
            .gap_2()
            .opacity(if visible { 1.0 } else { 0.0 })
            .child(div().text_size(px(10.5)).text_color(rgb(0x5b6272)).child(format_message_timestamp(timestamp)))
            .child(
                div()
                    .id(SharedString::from(format!("msg-copy-{idx}")))
                    .size(px(22.0))
                    .rounded_md()
                    .hover(|s| s.bg(rgb(0x1f222e)))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.copy_message_content(idx, copy_text.clone(), cx);
                    }))
                    .child(icon(if just_copied { Icon::Check } else { Icon::Copy }, 12.0, if just_copied { 0x34d399 } else { 0x8b92a5 })),
            )
    }

    fn wrap_hover_meta(
        &self,
        id: SharedString,
        idx: usize,
        content: &str,
        timestamp: DateTime<Utc>,
        align_right: bool,
        body: gpui::AnyElement,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id(id)
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                if *hovering {
                    this.hovered_message = Some(idx);
                } else if this.hovered_message == Some(idx) {
                    this.hovered_message = None;
                }
                cx.notify();
            }))
            .child(body)
            .child(self.render_message_meta_row(idx, content, timestamp, align_right, cx))
            .into_any_element()
    }

    fn render_user_bubble(
        &self,
        idx: usize,
        author: &WhaleId,
        content: &str,
        images: &[ImageAttachment],
        timestamp: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut inner = div().flex().flex_col().gap_2();
        if !images.is_empty() {
            let mut img_row = div().flex().flex_row().flex_wrap().gap_2();
            for (img_idx, att) in images.iter().enumerate() {
                let cached = self
                    .image_preview_cache
                    .get(&attachment_cache_key(att))
                    .cloned()
                    .or_else(|| decode_attachment_preview(att));
                if let Some(preview) = cached {
                    let (pz, lz) = (preview.clone(), att.filename.clone());
                    img_row = img_row.child(
                        div()
                            .id(SharedString::from(format!("msg-img-{idx}-{img_idx}")))
                            .w(px(176.0))
                            .h(px(124.0))
                            .rounded_lg()
                            .overflow_hidden()
                            .bg(rgb(0x0f1219))
                            .border_1()
                            .border_color(rgba(0xffffff1a))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                this.lightbox_image = Some((pz.clone(), lz.clone()));
                                cx.notify();
                            }))
                            .child(img(preview).size_full().object_fit(ObjectFit::Cover)),
                    );
                } else {
                    img_row = img_row.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x161b28))
                            .border_1()
                            .border_color(rgb(0x2d3a55))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(rgb(0x9ca3af))
                            .child(icon(Icon::Image, 12.5, 0x93c5fd))
                            .child(att.filename.clone().unwrap_or_else(|| att.media_type.clone())),
                    );
                }
            }
            inner = inner.child(img_row);
        }
        if !content.is_empty() {
            inner = inner.child(content.to_string());
        }

        let is_local = self.is_local_author(author);
        let bubble = if is_local {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .justify_end()
                .child(
                    div()
                        .max_w(px(560.0))
                        .min_w_0()
                        .overflow_hidden()
                        .px_4()
                        .py_2p5()
                        .rounded(px(16.0))
                        .rounded_tr(px(4.0))
                        .bg(rgb(0x1e2638))
                        .border_1()
                        .border_color(rgb(0x2d3a55))
                        .text_sm()
                        .text_color(rgb(0xf3f4f6))
                        .child(inner),
                )
                .into_any_element()
        } else {
            let (name, accent) = self.resolve_peer_author(author);
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_start()
                .gap_1()
                .child(
                    div()
                        .px_1()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(div().size(px(6.0)).rounded_full().bg(rgb(accent)))
                        .child(div().text_size(px(11.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(0x9ca3af)).child(name)),
                )
                .child(
                    div()
                        .max_w(px(560.0))
                        .min_w_0()
                        .overflow_hidden()
                        .px_4()
                        .py_2p5()
                        .rounded(px(16.0))
                        .rounded_tl(px(4.0))
                        .bg(rgb(0x181b24))
                        .border_1()
                        .border_color(rgb(0x272c3a))
                        .text_sm()
                        .text_color(rgb(0xe5e7eb))
                        .child(inner),
                )
                .into_any_element()
        };

        self.wrap_hover_meta(SharedString::from(format!("msg-hover-user-{idx}")), idx, content, timestamp, is_local, bubble, cx)
    }

    fn render_event(&self, idx: usize, ev: &ThreadEvent, cx: &mut Context<Self>) -> gpui::AnyElement {
        let standard = self.message_style == MessageStyle::Standard;
        match ev {
            ThreadEvent::UserMessage { author, content, images, timestamp, .. } => {
                self.render_user_bubble(idx, author, content, images, *timestamp, cx)
            }
            ThreadEvent::AssistantMessage { content, reasoning_summary, timestamp, .. } => {
                let expanded = self.is_item_expanded(idx);
                let reasoning_el = reasoning_summary.as_ref().map(|reasoning| {
                    if standard {
                        div()
                            .id(SharedString::from(format!("std-reason-{idx}")))
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(rgb(0x131524))
                            .border_1()
                            .border_color(rgb(0x252842))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.toggle_item_expanded(idx, cx)))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0x818cf8)).child(if expanded { "Reasoning  (hide)" } else { "Reasoning  (show)" }))
                            .when(expanded, |el| el.child(div().w_full().min_w_0().text_xs().text_color(rgb(0xa5b4fc)).child(reasoning.clone())))
                            .into_any_element()
                    } else {
                        div()
                            .id(SharedString::from(format!("subtle-reason-{idx}")))
                            .w_full()
                            .min_w_0()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.toggle_item_expanded(idx, cx)))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(rgb(0x6b7280))
                                    .hover(|s| s.text_color(rgb(0x9ca3af)))
                                    .child(icon(if expanded { Icon::ChevronDown } else { Icon::ChevronRight }, 12.0, 0x6b7280))
                                    .child("Thought process"),
                            )
                            .when(expanded, |el| el.child(div().w_full().min_w_0().pl_3().border_l_1().border_color(rgb(0x272a38)).text_xs().text_color(rgb(0x9ca3af)).child(reasoning.clone())))
                            .into_any_element()
                    }
                });

                let text_el = render_markdown(&format!("asst-md-{idx}"), content, cx);
                let body = if standard {
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .p_4()
                        .rounded_xl()
                        .bg(rgb(0x15171f))
                        .border_1()
                        .border_color(rgb(0x222532))
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0x9ca3af)).child("Assistant"))
                        .when_some(reasoning_el, |el, r| el.child(r))
                        .child(text_el)
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .px_1()
                        .when_some(reasoning_el, |el, r| el.child(r))
                        .child(text_el)
                        .into_any_element()
                };
                self.wrap_hover_meta(SharedString::from(format!("msg-hover-asst-{idx}")), idx, content, *timestamp, false, body, cx)
            }
            ThreadEvent::ToolInvoked { .. } => div().into_any_element(),
            ThreadEvent::ToolCompleted { result, .. } => div()
                .w_full()
                .min_w_0()
                .px_1()
                .text_xs()
                .text_color(if result.is_error { rgb(0xf87171) } else { rgb(0x6b7280) })
                .child(format!(
                    "{} {}",
                    result.name,
                    if result.is_error { "failed" } else { "completed" }
                ))
                .into_any_element(),
            ThreadEvent::ReasoningDelta { delta, .. } => div()
                .when(!standard, |el| el.px_1())
                .text_xs()
                .text_color(if standard { rgb(0x818cf8) } else { rgb(0x6b7280) })
                .child(delta.clone())
                .into_any_element(),
        }
    }
}

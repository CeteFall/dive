use super::helpers::*;
use super::ui_kit::{divider, icon_btn, menu_row, popover_card, section_heading};
use super::*;
use crate::composer_triggers::{ActiveTrigger, TriggerKind};
use crate::icons::{Icon, icon};
use dive_proto::{ProviderProtocol, ReasoningEffort, SandboxMode, ThreadId};
use gpui::{
    ClipboardItem, Context, FontWeight, Image, MouseButton, ObjectFit, SharedString, div, img,
    prelude::*, px, rgb, rgba,
};
use std::sync::Arc;

impl DiveApp {
    pub(super) fn render_thread_menu_overlay(
        &self,
        thread_id: ThreadId,
        anchor: MenuAnchor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let summary = self.threads.iter().find(|t| t.id == thread_id);
        let pinned = summary.is_some_and(|t| t.pinned);
        let archived = summary.is_some_and(|t| t.archived);
        let shared = summary.is_some_and(|t| t.shared_in_ocean);
        let title_preview = summary.map_or_else(|| "Session".into(), |t| t.title.clone());

        let menu_card = popover_card("thread-action-popover", 220.0)
            .p_1p5()
            .gap_0p5()
            .child(div().px_2p5().py_1().min_w_0().truncate().text_size(px(10.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(0x6b7280)).child(title_preview))
            .child(divider())
            .child(menu_row("menu-generate-title", Icon::Sparkles, "Generate title", false).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.generate_thread_title(thread_id, cx))))
            .child(menu_row("menu-rename", Icon::Pencil, "Rename", false).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| this.begin_rename(thread_id, w, cx))))
            .child(menu_row("menu-pin", Icon::Pin, if pinned { "Unpin" } else { "Pin" }, false).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.toggle_pin_thread(thread_id, !pinned, cx))))
            .child(menu_row("menu-share", Icon::Globe, if shared { "Local only" } else { "Share in Ocean" }, false).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.toggle_share_thread(thread_id, !shared, cx))))
            .child(divider())
            .child(menu_row("menu-duplicate", Icon::Copy, "Duplicate", false).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.duplicate_thread(thread_id, cx))))
            .child(menu_row("menu-copy-id", Icon::Copy, "Copy ID", false).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                this.thread_menu = None;
                cx.write_to_clipboard(ClipboardItem::new_string(thread_id.0.to_string()));
                this.show_toast("Copied thread ID to clipboard.", false, cx);
            })))
            .child(menu_row("menu-archive", Icon::Archive, if archived { "Restore" } else { "Archive" }, false).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.toggle_archive_thread(thread_id, !archived, cx))))
            .child(divider())
            .child(menu_row("menu-delete", Icon::Trash, "Delete", true).on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.delete_thread(thread_id, cx))));

        let menu_p = anim_progress(self.menu_opened_at, 115.0);
        let positioned = match anchor {
            MenuAnchor::Sidebar => div()
                .absolute()
                .left(px(self.sidebar_width_px.max(20.0) - 8.0))
                .top(px((self.thread_menu_y - (1.0 - menu_p) * 6.0).max(40.0)))
                .opacity(menu_p)
                .child(menu_card),
        };

        div()
            .id("thread-menu-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.thread_menu = None;
                this.menu_opened_at = None;
                cx.notify();
            }))
            .child(positioned)
    }

    pub(super) fn render_composer_popover_overlay(
        &self,
        popover: ComposerPopover,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card = match popover {
            ComposerPopover::ProviderModel => self.render_provider_model_card(cx).into_any_element(),
            ComposerPopover::Effort => self.render_effort_card(cx).into_any_element(),
            ComposerPopover::Sandbox => self.render_sandbox_card(cx).into_any_element(),
        };

        let align_right = matches!(popover, ComposerPopover::ProviderModel | ComposerPopover::Effort);
        let pop_p = anim_progress(self.popover_opened_at, 115.0);
        let term_offset = if self.terminal_open { 220.0 } else { 0.0 };
        let img_offset = if self.pending_images.is_empty() { 0.0 } else { 64.0 };
        let pop_pb = 86.0 + term_offset + img_offset + pop_p * 8.0;

        div()
            .id("composer-popover-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .flex_row()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.composer_popover = None;
                this.popover_opened_at = None;
                cx.notify();
            }))
            .when(self.sidebar_width_px > 0.5, |el| el.child(div().w(px(self.sidebar_width_px)).flex_shrink_0()))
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
            .when(self.side_panel_open, |el| el.child(div().w(px(340.0)).flex_shrink_0()))
    }

    fn render_provider_model_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_pid = self.runtime_settings.active_provider_id.clone();
        let active_model = self.runtime_settings.active_model.clone();
        let active_models = self.active_provider().map(|p| p.models.clone()).unwrap_or_default();

        let mut provider_list = div().flex().flex_col().gap_0p5();
        for p in &self.runtime_settings.providers {
            let sel = p.id == active_pid;
            let local = provider_is_local_no_key(p);
            let pid = p.id.clone();
            let dot = if p.has_api_key { 0x34d399 } else if local { 0x38bdf8 } else { 0x6b7280 };
            provider_list = provider_list.child(
                div()
                    .id(SharedString::from(format!("pop-prov-{}", p.id)))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if sel { rgb(0x212636) } else { rgba(0x00000000) })
                    .hover(|s| s.bg(rgb(0x232838)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.select_provider(pid.clone(), None, false, cx)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(div().size(px(5.5)).rounded_full().bg(rgb(dot)))
                            .child(div().truncate().text_xs().font_weight(if sel { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(rgb(0xf3f4f6)).child(p.name.clone()))
                            .when(p.protocol == ProviderProtocol::Anthropic, |el| {
                                el.child(div().flex_shrink_0().px_1().rounded_sm().bg(rgb(0x2a1f3d)).text_size(px(9.5)).text_color(rgb(0xc4b5fd)).child("Anthropic"))
                            }),
                    )
                    .when(sel, |el| el.child(icon(Icon::Check, 13.0, 0x60a5fa))),
            );
        }

        let mut model_list = div().flex().flex_col().gap_0p5();
        for m in active_models {
            let sel = m == active_model;
            let mc = m.clone();
            model_list = model_list.child(
                div()
                    .id(SharedString::from(format!("pop-model-{m}")))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if sel { rgb(0x212636) } else { rgba(0x00000000) })
                    .hover(|s| s.bg(rgb(0x232838)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.select_model(mc.clone(), true, cx)))
                    .child(div().flex_1().min_w_0().truncate().text_xs().font_weight(if sel { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(rgb(0xe5e7eb)).child(m))
                    .when(sel, |el| el.child(icon(Icon::Check, 13.0, 0x60a5fa))),
            );
        }

        let cur_eff = self.runtime_settings.reasoning_effort;
        let eff_strip = div()
            .p_0p5()
            .rounded_lg()
            .bg(rgb(0x101218))
            .border_1()
            .border_color(rgb(0x222532))
            .flex()
            .flex_row()
            .gap_0p5()
            .children(ReasoningEffort::ALL.into_iter().map(|eff| {
                let sel = eff == cur_eff;
                div()
                    .id(SharedString::from(format!("pop-inline-eff-{}", eff.label())))
                    .flex_1()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if sel { rgb(0x252a38) } else { rgba(0x00000000) })
                    .hover(move |s| s.bg(if sel { rgb(0x252a38) } else { rgb(0x1a1d27) }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.5))
                    .font_weight(if sel { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                    .text_color(if sel { rgb(0xf3f4f6) } else { rgb(0x8b92a5) })
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_reasoning_effort(eff, false, cx)))
                    .child(eff.label())
            }));

        popover_card("composer-popover-card", 300.0)
            .child(
                div()
                    .px_2p5()
                    .pt_0p5()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(10.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(0x6b7280)).child("PROVIDER"))
                    .child(
                        icon_btn("pop-manage-providers", 22.0)
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                this.composer_popover = None;
                                this.set_settings_open(Some(SettingsTab::Models), cx);
                            }))
                            .child(icon(Icon::Settings, 12.5, 0x8b92a5)),
                    ),
            )
            .child(provider_list)
            .child(divider())
            .child(section_heading("MODEL"))
            .child(model_list)
            .child(divider())
            .child(section_heading("EFFORT"))
            .child(eff_strip)
            .child(divider())
            .child(
                div()
                    .id("pop-add-provider")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x232838)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(0x93c5fd))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                        this.composer_popover = None;
                        this.set_settings_open(Some(SettingsTab::Models), cx);
                        this.start_custom_provider_form(w, cx);
                    }))
                    .child(icon(Icon::Plus, 12.5, 0x60a5fa))
                    .child("Add Provider..."),
            )
    }

    fn render_effort_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.runtime_settings.reasoning_effort;
        let rows = div().flex().flex_col().gap_0p5().children(ReasoningEffort::ALL.into_iter().map(|effort| {
            let sel = effort == current;
            let desc = match effort {
                ReasoningEffort::Off => "Disable reasoning tokens",
                ReasoningEffort::Low => "Fast, concise thinking",
                ReasoningEffort::Medium => "Balanced reasoning depth",
                ReasoningEffort::High => "Thorough multi-step analysis",
                ReasoningEffort::Max => "Maximum thinking budget",
            };
            div()
                .id(SharedString::from(format!("pop-effort-{}", effort.label())))
                .w_full()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .bg(if sel { rgb(0x212636) } else { rgba(0x00000000) })
                .hover(|s| s.bg(rgb(0x232838)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_reasoning_effort(effort, true, cx)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(div().text_xs().font_weight(if sel { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(rgb(0xf3f4f6)).child(effort.label()))
                        .child(div().text_size(px(10.0)).text_color(rgb(0x6b7280)).child(desc)),
                )
                .when(sel, |el| el.child(icon(Icon::Check, 13.0, 0x818cf8)))
        }));

        popover_card("composer-popover-card", 256.0)
            .child(
                div()
                    .px_2p5()
                    .pt_0p5()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(icon(Icon::Zap, 11.5, 0x818cf8))
                    .child(div().text_size(px(10.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(0x6b7280)).child("REASONING EFFORT")),
            )
            .child(rows)
    }

    fn render_sandbox_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.runtime_settings.sandbox_mode;
        let rows = div().flex().flex_col().gap_1().children(SandboxMode::ALL.into_iter().map(|mode| {
            let sel = mode == current;
            let full = mode == SandboxMode::FullAccess;
            let (ic, dot) = match mode {
                SandboxMode::ReadOnly => (Icon::Eye, 0x60a5fa),
                SandboxMode::WorktreeOnly => (Icon::Shield, 0x34d399),
                SandboxMode::FullAccess => (Icon::AlertTriangle, 0xf59e0b),
            };
            div()
                .id(SharedString::from(format!("pop-sandbox-{}", mode.label())))
                .w_full()
                .px_2p5()
                .py_2()
                .rounded_lg()
                .cursor_pointer()
                .bg(if sel && full { rgb(0x2b1d0e) } else if sel { rgb(0x212636) } else { rgba(0x00000000) })
                .hover(move |s| s.bg(if full { rgb(0x2b1d0e) } else { rgb(0x232838) }))
                .flex()
                .flex_row()
                .items_start()
                .justify_between()
                .gap_2()
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.set_sandbox_mode(mode, true, cx)))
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
                                .child(icon(ic, 13.0, dot))
                                .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(if full { rgb(0xfbbf24) } else { rgb(0xf3f4f6) }).child(mode.label())),
                        )
                        .child(div().text_size(px(10.0)).text_color(rgb(0x9ca3af)).child(mode.description())),
                )
                .when(sel, |el| el.child(icon(Icon::Check, 13.0, dot)))
        }));

        popover_card("composer-popover-card", 312.0)
            .child(section_heading("SANDBOX MODE"))
            .child(rows)
    }

    pub(super) fn render_composer_autocomplete_overlay(
        &self,
        trigger: &ActiveTrigger,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let term_offset = if self.terminal_open { 220.0 } else { 0.0 };
        let img_offset = if self.pending_images.is_empty() { 0.0 } else { 64.0 };
        let pb = 98.0 + term_offset + img_offset;

        let mut list = div()
            .id("composer-ac-scroll")
            .max_h(px(236.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_0p5();

        if self.composer_candidates.is_empty() {
            let msg = match trigger.kind {
                TriggerKind::File if self.effective_project_dir().is_none() => "Attach a project to reference files with @",
                TriggerKind::File => "No matching project files",
                TriggerKind::Skill => "No matching skills",
                TriggerKind::Command => "No matching commands",
            };
            list = list.child(div().px_2p5().py_2().text_xs().text_color(rgb(0x6b7280)).child(msg));
        } else {
            for (idx, item) in self.composer_candidates.iter().enumerate() {
                let sel = idx == self.composer_selected_idx;
                let (ic, col) = match item.kind {
                    TriggerKind::File => (Icon::FileCode, 0x60a5fa),
                    TriggerKind::Skill => (Icon::Sparkles, 0xc084fc),
                    TriggerKind::Command => (Icon::CommandIcon, 0x34d399),
                };
                list = list.child(
                    div()
                        .id(SharedString::from(format!("composer-ac-{idx}")))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if sel { rgb(0x212636) } else { rgba(0x00000000) })
                        .hover(|s| s.bg(rgb(0x232838)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| {
                            cx.stop_propagation();
                            this.accept_composer_candidate(idx, w, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .min_w_0()
                                .gap_2()
                                .child(icon(ic, 13.0, col))
                                .child(div().flex_shrink_0().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xf3f4f6)).child(item.label.clone())),
                        )
                        .when(!item.detail.is_empty(), |el| {
                            el.child(div().min_w_0().truncate().text_size(px(11.0)).text_color(rgb(0x6b7280)).child(item.detail.clone()))
                        }),
                );
            }
        }

        let card = popover_card("composer-autocomplete-card", 420.0)
            .p_1p5()
            .max_h(px(280.0))
            .gap_1()
            .child(
                div()
                    .px_2p5()
                    .pt_0p5()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(10.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(0x6b7280)).child(trigger.kind.heading()))
                    .child(div().text_size(px(10.0)).text_color(rgb(0x525866)).child("↑↓ navigate · ⇥ / ↩ select")),
            )
            .child(list);

        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(pb))
            .flex()
            .flex_row()
            .when(self.sidebar_width_px > 0.5, |el| el.child(div().w(px(self.sidebar_width_px)).flex_shrink_0()))
            .child(div().flex_1().min_w_0().px_6().child(div().mx_auto().w_full().max_w(px(780.0)).child(card)))
            .when(self.side_panel_open, |el| el.child(div().w(px(340.0)).flex_shrink_0()))
    }

    pub(super) fn render_project_menu_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_id = self.runtime_settings.active_project_id.clone();
        let no_proj_sel = active_id.is_none();
        let no_proj_count = self.thread_count_for_scope(None);
        let p = anim_progress(self.project_menu_opened_at, 115.0);

        let mut project_rows = div().flex().flex_col().gap_0p5();
        if self.runtime_settings.projects.is_empty() {
            project_rows = project_rows.child(div().px_2p5().py_1p5().text_size(px(11.0)).text_color(rgb(0x6b7280)).child("No project folders added yet"));
        } else {
            for proj in &self.runtime_settings.projects {
                let sel = active_id.as_deref() == Some(proj.id.as_str());
                let (pid_sel, pid_rm) = (proj.id.clone(), proj.id.clone());
                let count = self.thread_count_for_scope(Some(&proj.path));
                project_rows = project_rows.child(
                    div()
                        .id(SharedString::from(format!("proj-row-{}", proj.id)))
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if sel { rgb(0x212636) } else { rgba(0x00000000) })
                        .hover(|s| s.bg(rgb(0x232838)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.select_project(Some(pid_sel.clone()), cx)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(icon(Icon::Folder, 13.5, if sel { 0x60a5fa } else { 0x8b92a5 }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(div().truncate().text_xs().font_weight(if sel { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(rgb(0xf3f4f6)).child(proj.name.clone()))
                                        .child(div().truncate().text_size(px(10.0)).text_color(rgb(0x6b7280)).child(shorten_home_path(&proj.path))),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_shrink_0()
                                .gap_1()
                                .when(count > 0, |el| el.child(div().text_size(px(10.0)).text_color(rgb(0x6b7280)).child(format!("{count}"))))
                                .when(sel, |el| el.child(icon(Icon::Check, 12.5, 0x60a5fa)))
                                .child(
                                    icon_btn(format!("proj-rm-{}", proj.id), 20.0)
                                        .hover(|s| s.bg(rgb(0x3a1b20)))
                                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.remove_project(pid_rm.clone(), cx);
                                        }))
                                        .child(icon(Icon::X, 11.0, 0x6b7280)),
                                ),
                        ),
                );
            }
        }

        let card = popover_card("project-switcher-popover", 292.0)
            .gap_1()
            .child(
                div()
                    .id("proj-mode-none")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if no_proj_sel { rgb(0x212636) } else { rgba(0x00000000) })
                    .hover(|s| s.bg(rgb(0x232838)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.select_project(None, cx)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::MessageSquare, 13.5, if no_proj_sel { 0x60a5fa } else { 0x8b92a5 }))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(div().text_xs().font_weight(if no_proj_sel { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(rgb(0xf3f4f6)).child("No Project"))
                                    .child(div().text_size(px(10.0)).text_color(rgb(0x6b7280)).child("Chat without a workspace")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when(no_proj_count > 0, |el| el.child(div().text_size(px(10.0)).text_color(rgb(0x6b7280)).child(format!("{no_proj_count}"))))
                            .when(no_proj_sel, |el| el.child(icon(Icon::Check, 12.5, 0x60a5fa))),
                    ),
            )
            .child(divider())
            .child(section_heading("PROJECTS"))
            .child(project_rows)
            .child(divider())
            .child(
                div()
                    .id("proj-add-folder")
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x202431)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(0xd1d5db))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.open_add_project_picker(cx)))
                    .child(icon(Icon::FolderPlus, 13.5, 0x60a5fa))
                    .child("Add project..."),
            );

        let left_px = if self.sidebar_open { self.sidebar_width_px + 16.0 } else { 80.0 };
        div()
            .id("project-menu-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.project_menu_open = false;
                this.project_menu_opened_at = None;
                cx.notify();
            }))
            .child(div().absolute().left(px(left_px)).top(px(48.0 - (1.0 - p) * 6.0)).opacity(p).child(card))
    }

    pub(super) fn render_workspace_card_popover_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let right_px = if self.side_panel_open { 356.0 } else { 16.0 };
        div()
            .id("workspace-card-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.workspace_card_popover_open = false;
                cx.notify();
            }))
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
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.lightbox_image = None;
                cx.notify();
            }))
            .child(
                div()
                    .id("image-lightbox-card")
                    .max_w(px(960.0))
                    .max_h(px(640.0))
                    .p_2()
                    .rounded_xl()
                    .bg(rgb(0x12141c))
                    .border_1()
                    .border_color(rgba(0xffffff22))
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
                            .child(div().text_xs().text_color(rgb(0x9ca3af)).child(filename.unwrap_or_else(|| "Image Preview".into())))
                            .child(
                                icon_btn("image-lightbox-close", 24.0)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.lightbox_image = None;
                                        cx.notify();
                                    }))
                                    .child(icon(Icon::X, 14.0, 0x9ca3af)),
                            ),
                    )
                    .child(img(image).max_w(px(920.0)).max_h(px(580.0)).rounded_lg().object_fit(ObjectFit::Contain)),
            )
    }
}

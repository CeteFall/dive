use super::actions::toggle_disclosure_key;
use super::helpers::*;
use super::ui_kit::icon_btn_hover;
use super::*;
use crate::composer_triggers::find_session_ref_spans;
use crate::diff::{
    compute_added_file_diff, compute_line_diff, looks_like_unified_diff, parse_unified_diff,
    render_diff_card, summarize_tool_diff_stats,
};
use crate::icons::{Icon, context_ring, icon, icon_rotated};
use crate::markdown::{
    extract_url_titles_from_text, highlight_code, lang_from_path, normalize_url_key,
    render_code_card, render_markdown, render_markdown_compact, shimmer_text,
    stabilize_streaming_markdown,
};
use crate::selectable_text::{InlineBadge, LinkSpan};
use crate::text_input::INLINE_BADGE_SPACER;
use chrono::{DateTime, Utc};
use dive_proto::{
    FileAttachment, ImageAttachment, ReasoningEffort, SandboxMode, ThreadEvent, ToolCall,
    ToolResult, WhaleId,
};
use gpui::{
    Context, FontWeight, HighlightStyle, Hsla, MouseButton, MouseMoveEvent, MouseUpEvent,
    ObjectFit, ScrollEvent, SharedString, StyledText, Window, div, img, prelude::*, px, rgb, rgba,
};
use std::collections::HashSet;
use std::time::Duration;

const WORK_GROUP_TAIL_PREVIEW: usize = 16;
const THINKING_PREVIEW_LINES: usize = 24;
const OUTPUT_HEAD_PREVIEW_LINES: usize = 14;
const OUTPUT_TAIL_PREVIEW_LINES: usize = 12;
const DIFF_PREVIEW_LINES: usize = 40;

/// Produces a clean head+tail inline preview when `text` exceeds `head + tail + 2` lines,
/// returning `(display_text, total_lines, hidden_lines)`.
fn clip_text_head_tail(text: &str, head: usize, tail: usize) -> (String, usize, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total <= head + tail + 2 {
        return (text.to_string(), total, 0);
    }
    let hidden = total - head - tail;
    let mut out = String::with_capacity(text.len().min(4096));
    for l in &lines[..head] {
        out.push_str(l);
        out.push('\n');
    }
    out.push_str(&format!("... ({hidden} lines omitted) ...\n"));
    for (idx, l) in lines[total - tail..].iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(l);
    }
    (out, total, hidden)
}

/// Produces a first-N-lines inline preview for narrative blocks (like thinking traces),
/// returning `(display_text, total_lines, hidden_lines)`.
fn clip_text_head(text: &str, max_lines: usize) -> (String, usize, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total <= max_lines + 2 {
        return (text.to_string(), total, 0);
    }
    let hidden = total - max_lines;
    (lines[..max_lines].join("\n"), total, hidden)
}

enum WorkLogEntry<'a> {
    Thinking {
        ev_idx: usize,
        text: String,
    },
    Tool {
        ev_idx: usize,
        call: &'a ToolCall,
        result: Option<&'a ToolResult>,
    },
}

impl DiveApp {
    fn toggle_full_item(&mut self, key: String, cx: &mut Context<Self>) {
        if toggle_disclosure_key(&mut self.expanded_full_items, key) {
            self.unpin_auto_scroll();
        }
        cx.notify();
    }

    fn render_disclosure_pill(
        &self,
        id: &str,
        key: String,
        label: String,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
        div()
            .id(SharedString::from(id.to_string()))
            .self_start()
            .px_2()
            .py(px(2.5))
            .rounded_md()
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border_subtle))
            .hover(move |s| s.bg(rgb(theme.row_hover)).text_color(rgb(theme.text)))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_full_item(key.clone(), cx);
                }),
            )
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(theme.text_muted))
            .child(label)
            .into_any_element()
    }
    pub(super) fn render_workspace_view(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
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
        let title_gen = self
            .active_thread
            .is_some_and(|tid| self.generating_titles.contains(&tid));
        let pulse = 0.45 + 0.55 * (self.anim_epoch.elapsed().as_secs_f32() * 5.0).sin().abs();
        let topbar_pl = 80.0 - 60.0 * (self.sidebar_width_px / SIDEBAR_FULL_WIDTH).clamp(0.0, 1.0);

        let theme = self.theme();
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(theme.canvas))
            .child(self.render_topbar(
                topbar_pl,
                in_no_project,
                session_project_label,
                title_gen,
                pulse,
                active_title,
                title_caret,
                title_typing,
                cx,
            ))
            .when_some(self.renaming_thread, |el, _| {
                el.child(self.render_rename_bar(cx))
            })
            .child(self.render_conversation_column(cx))
            .child(self.render_composer(in_no_project, cx))
            .when(self.terminal_open, |el| {
                el.child(self.render_bottom_terminal_panel(cx))
            })
            .when_some(self.toast.clone(), |el, (msg, is_err)| {
                el.child(self.render_toast_banner(msg, is_err, cx))
            })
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
        let theme = self.theme();
        div()
            .h(px(44.0))
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .pl(px(topbar_pl))
            .pr_4()
            .border_b_1()
            .border_color(rgb(theme.border_subtle))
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
                            icon_btn_hover("topbar-expand-sidebar", 26.0, theme.row_hover)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.set_sidebar_open(true, cx)),
                                )
                                .child(icon(Icon::PanelLeft, 15.0, theme.text_muted)),
                        )
                        .child(
                            icon_btn_hover("topbar-new-thread", 26.0, theme.row_hover)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, w, cx| {
                                        this.open_new_session_modal(w, cx);
                                    }),
                                )
                                .child(icon(Icon::SquarePen, 15.0, theme.text_muted)),
                        )
                    })
                    .when(self.env_store.environments.len() > 1, |el| {
                        let is_remote = self.is_remote_active();
                        let env_label = self.env_display_name(&self.active_env_id);
                        let online = self.daemon_online;
                        el.child(
                            div()
                                .id("topbar-env-chip")
                                .flex_shrink_0()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(theme.text_secondary))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.toggle_project_menu(cx)),
                                )
                                .child(icon(
                                    if is_remote {
                                        Icon::Server
                                    } else {
                                        Icon::Laptop
                                    },
                                    12.0,
                                    theme.text_muted,
                                ))
                                .child(
                                    div()
                                        .size(px(5.5))
                                        .rounded_full()
                                        .bg(rgb(if online {
                                            theme.success
                                        } else {
                                            theme.text_faint
                                        })),
                                )
                                .child(env_label)
                                .child(icon(Icon::ChevronDown, 10.5, theme.text_faint)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(rgb(theme.text_faint))
                                .child("/"),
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
                            .hover(move |s| s.bg(rgb(theme.row_hover)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.toggle_project_menu(cx)),
                            )
                            .child(icon(
                                if in_no_project {
                                    Icon::MessageSquare
                                } else {
                                    Icon::Folder
                                },
                                12.5,
                                if in_no_project {
                                    theme.text_faint
                                } else {
                                    theme.accent
                                },
                            ))
                            .child(project_label.unwrap_or_else(|| "No Project".into())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(rgb(theme.text_faint))
                            .child("/"),
                    )
                    .when(title_gen, |el| {
                        el.child(div().flex_shrink_0().opacity(pulse).child(icon(
                            Icon::Sparkles,
                            13.0,
                            theme.accent,
                        )))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if title_caret && title_typing {
                                rgb(theme.accent)
                            } else {
                                rgb(theme.text)
                            })
                            .child(active_title),
                    )
                    .when(title_caret, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .w(px(1.5))
                                .h(px(14.0))
                                .rounded_full()
                                .bg(rgb(theme.accent)),
                        )
                    }),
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
                        icon_btn_hover("topbar-toggle-workspace-card", 28.0, theme.row_hover)
                            .bg(if card_active {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.thread_menu = None;
                                    this.composer_popover = None;
                                    this.project_menu_open = false;
                                    if this.workspace_card_can_dock() {
                                        this.workspace_card_pinned = !this.workspace_card_pinned;
                                        this.workspace_card_popover_open = false;
                                    } else {
                                        this.workspace_card_popover_open =
                                            !this.workspace_card_popover_open;
                                    }
                                    if this.workspace_card_pinned
                                        || this.workspace_card_popover_open
                                    {
                                        this.refresh_workspace_info(cx);
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(icon(
                                Icon::WorkspaceCard,
                                15.0,
                                if card_active {
                                    theme.text
                                } else {
                                    theme.text_muted
                                },
                            ))
                    })
                    .child(
                        icon_btn_hover("topbar-toggle-terminal", 28.0, theme.row_hover)
                            .bg(if self.terminal_open {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, w, cx| this.toggle_terminal(w, cx)),
                            )
                            .child(icon(
                                Icon::PanelBottom,
                                15.0,
                                if self.terminal_open {
                                    theme.text
                                } else {
                                    theme.text_muted
                                },
                            )),
                    )
                    .child(
                        icon_btn_hover("topbar-toggle-side-panel", 28.0, theme.row_hover)
                            .bg(if self.side_panel_open {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.toggle_side_panel(cx)),
                            )
                            .child(icon(
                                Icon::PanelRight,
                                15.0,
                                if self.side_panel_open {
                                    theme.text
                                } else {
                                    theme.text_muted
                                },
                            )),
                    ),
            )
    }

    fn render_rename_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        div()
            .flex_shrink_0()
            .mx_6()
            .mt_3()
            .px_3()
            .py_1p5()
            .rounded_lg()
            .bg(rgb(theme.surface_overlay))
            .border_1()
            .border_color(rgb(theme.border_strong))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(icon(Icon::Pencil, 13.0, theme.text_muted))
            .child(self.rename_input.clone())
            .child(
                icon_btn_hover("rename-save-btn", 26.0, theme.accent)
                    .bg(rgb(theme.accent))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            let t = this.rename_input.read(cx).text();
                            this.commit_rename(t, w, cx);
                        }),
                    )
                    .child(icon(Icon::Check, 14.0, 0xffffff)),
            )
            .child(
                icon_btn_hover("rename-cancel-btn", 26.0, theme.row_hover)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            this.renaming_thread = None;
                            this.focus_prompt(w, cx);
                            cx.notify();
                        }),
                    )
                    .child(icon(Icon::X, 14.0, theme.text_muted)),
            )
    }

    fn render_toast_banner(
        &self,
        msg: SharedString,
        is_err: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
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
            .absolute()
            .top(px(52.0))
            .right(px(20.0))
            .max_w(px(360.0))
            .px_3()
            .py_1p5()
            .rounded_lg()
            .opacity(fade_in * fade_out)
            .bg(rgb(theme.surface_overlay))
            .border_1()
            .border_color(rgb(theme.border_strong))
            .shadow_lg()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_shrink_0()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(rgb(if is_err {
                        theme.error
                    } else {
                        theme.text_muted
                    })),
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
            )
            .child(
                icon_btn_hover("dismiss-toast", 18.0, theme.row_hover)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.toast = None;
                            cx.notify();
                        }),
                    )
                    .child(icon(Icon::X, 11.0, theme.text_faint)),
            )
    }

    pub(super) fn execution_dock_offset_px(&self) -> f32 {
        let tasks = self.active_session_tasks();
        let subagents = self.active_session_subagents();
        let done = tasks.iter().filter(|t| t.status == "completed").count();
        let has_active_tasks = !tasks.is_empty() && done < tasks.len();
        let thread_running = self.is_active_thread_running();
        let has_running_sub = thread_running
            && subagents
                .iter()
                .any(|s| s.status == dive_proto::SubagentRunStatus::Running);
        let visible = self.execution_dock_tab.is_some()
            || has_running_sub
            || (thread_running && (!subagents.is_empty() || has_active_tasks));
        if !visible {
            return 0.0;
        }
        let header_h = 36.0;
        match self.execution_dock_tab {
            None => header_h,
            Some(ExecutionDockTab::Plan) => {
                let body_h = (tasks.len() as f32 * 24.0 + 24.0).min(210.0);
                header_h + body_h
            }
            Some(ExecutionDockTab::Subagent(_)) => header_h + 276.0,
        }
    }

    fn format_dock_tool_line(call: &dive_proto::ToolCall) -> (&'static str, String) {
        let parsed: serde_json::Value =
            serde_json::from_str(&call.arguments_json).unwrap_or(serde_json::Value::Null);
        let target = match call.name.as_str() {
            "read_file" | "write_file" | "edit_file" | "multi_edit" | "list_dir" => {
                parsed["path"].as_str().unwrap_or("").to_string()
            }
            "search_text" => parsed["pattern"]
                .as_str()
                .map(|p| format!("\"{p}\""))
                .unwrap_or_default(),
            "find_files" => parsed["glob"]
                .as_str()
                .or_else(|| parsed["pattern"].as_str())
                .unwrap_or("")
                .to_string(),
            "run_command" => parsed["command"]
                .as_str()
                .map(|c| clip_one_line(c, 72))
                .unwrap_or_default(),
            "web_search" => parsed["query"].as_str().unwrap_or("").to_string(),
            "web_fetch" => parsed["url"].as_str().unwrap_or("").to_string(),
            _ => format_tool_input_preview(call)
                .map(|s| clip_one_line(&s, 64))
                .unwrap_or_default(),
        };
        let verb = match call.name.as_str() {
            "read_file" => "Read",
            "write_file" => "Write",
            "edit_file" | "multi_edit" => "Edit",
            "search_text" => "Search",
            "find_files" => "Find",
            "list_dir" => "List",
            "run_command" => "Run",
            "web_search" => "Web",
            "web_fetch" => "Fetch",
            "todo_write" => "Tasks",
            _ => "Tool",
        };
        (verb, clip_one_line(&target, 76))
    }

    fn render_subagent_dock_body(
        &self,
        sub: &dive_proto::SubagentActivity,
        spin_rad: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let is_running =
            self.is_active_thread_running() && sub.status == dive_proto::SubagentRunStatus::Running;
        let cancel_id = sub.subagent_id.clone();

        let mut stats = Vec::new();
        stats.push(if sub.mode == "workspace" {
            "workspace".to_string()
        } else {
            "read-only".to_string()
        });
        if sub.steps > 0 {
            stats.push(format!(
                "{} {}",
                sub.steps,
                if sub.steps == 1 { "step" } else { "steps" }
            ));
        }
        if sub.completion_tokens > 0 {
            stats.push(format!(
                "{} tok",
                format_compact_tokens(sub.completion_tokens)
            ));
        }
        if sub.elapsed_ms > 0 || !is_running {
            stats.push(format_subagent_elapsed_ms(sub.elapsed_ms));
        }
        let stats_line = stats.join(" · ");

        // Pair each ToolInvoked with its ToolCompleted result for clean status rendering.
        let mut results_by_id: HashMap<&str, &dive_proto::ToolResult> = HashMap::new();
        for ev in &self.subagent_events {
            if let ThreadEvent::ToolCompleted { result, .. } = ev {
                results_by_id.insert(result.tool_call_id.as_str(), result);
            }
        }

        let mut body_items = div().w_full().min_w_0().pl_2().flex().flex_col().gap_1();

        let mut rendered_any = false;
        for ev in &self.subagent_events {
            match ev {
                ThreadEvent::ToolInvoked { call, .. } => {
                    rendered_any = true;
                    let (verb, target) = Self::format_dock_tool_line(call);
                    let res = results_by_id.get(call.id.as_str()).copied();
                    let (ic, err_line) = match res {
                        Some(r) if r.is_error => (
                            icon(Icon::AlertTriangle, 11.5, theme.error).into_any_element(),
                            Some(clip_one_line(&r.output, 110)),
                        ),
                        Some(_) => (
                            icon(Icon::Check, 11.5, theme.success).into_any_element(),
                            None,
                        ),
                        None => (
                            if is_running {
                                icon_rotated(Icon::Loader, 11.5, theme.accent, spin_rad)
                                    .into_any_element()
                            } else {
                                icon(Icon::Square, 9.5, theme.text_faint).into_any_element()
                            },
                            None,
                        ),
                    };
                    body_items = body_items.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .min_w_0()
                                    .gap_2()
                                    .child(ic)
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(46.0))
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.text_muted))
                                            .child(verb),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(SharedString::from(
                                                self.appearance.code_font().to_string(),
                                            ))
                                            .text_size(px(11.5))
                                            .text_color(rgb(theme.text_secondary))
                                            .child(target),
                                    ),
                            )
                            .when_some(err_line, |el, err| {
                                el.child(
                                    div()
                                        .pl(px(20.0))
                                        .truncate()
                                        .text_size(px(11.0))
                                        .text_color(rgb(theme.error))
                                        .child(err),
                                )
                            }),
                    );
                }
                ThreadEvent::AssistantMessage { content, .. } => {
                    let trimmed = content.trim();
                    if !trimmed.is_empty() {
                        rendered_any = true;
                        body_items = body_items.child(
                            div()
                                .flex_shrink_0()
                                .py_1()
                                .text_size(px(12.5))
                                .line_height(px(18.0))
                                .text_color(rgb(theme.text))
                                .child(trimmed.to_string()),
                        );
                    }
                }
                _ => {}
            }
        }

        if !rendered_any {
            if let Some(err) = sub.error.as_deref().filter(|s| !s.trim().is_empty()) {
                body_items = body_items.child(
                    div()
                        .flex_shrink_0()
                        .py_1()
                        .text_size(px(12.0))
                        .text_color(rgb(theme.error))
                        .child(err.to_string()),
                );
            } else if let Some(activity) = sub
                .last_activity
                .as_deref()
                .filter(|s| !is_running && !s.trim().is_empty())
            {
                body_items = body_items.child(
                    div()
                        .flex_shrink_0()
                        .py_1()
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .text_color(rgb(theme.text_secondary))
                        .child(activity.to_string()),
                );
            } else {
                body_items = body_items.child(
                    div()
                        .flex_shrink_0()
                        .py_2()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .text_size(px(12.0))
                        .text_color(rgb(theme.text_muted))
                        .when(is_running || self.loading_subagent_events, |el| {
                            el.child(icon_rotated(Icon::Loader, 12.0, theme.accent, spin_rad))
                        })
                        .child(if self.loading_subagent_events {
                            "Loading transcript…".to_string()
                        } else if is_running {
                            sub.last_activity
                                .clone()
                                .unwrap_or_else(|| "Starting subagent…".to_string())
                        } else {
                            "No transcript events recorded.".to_string()
                        }),
                );
            }
        }

        div()
            .w_full()
            .min_w_0()
            .border_t_1()
            .border_color(rgb(theme.border_subtle))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_shrink_0()
                    .px_3p5()
                    .py_1p5()
                    .border_b_1()
                    .border_color(rgb(theme.border_subtle))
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
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text))
                                    .child(sub.task.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.0))
                                    .text_color(rgb(theme.text_faint))
                                    .child(stats_line),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when(is_running, |el| {
                                el.child(
                                    div()
                                        .id("dock-subagent-stop")
                                        .px_2()
                                        .py(px(1.5))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(rgb(theme.error_surface))
                                        .hover(move |s| s.opacity(0.85))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.cancel_subagent(cancel_id.clone(), cx);
                                            }),
                                        )
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.error))
                                        .child(icon(Icon::Square, 8.0, theme.error))
                                        .child("Stop"),
                                )
                            })
                            .child(
                                icon_btn_hover("dock-subagent-close", 22.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.close_execution_dock(cx);
                                        }),
                                    )
                                    .child(icon(Icon::X, 11.5, theme.text_muted)),
                            ),
                    ),
            )
            .child(
                div()
                    .id("execution-dock-subagent-scroll")
                    .w_full()
                    .h(px(236.0))
                    .overflow_y_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(&self.execution_dock_scroll)
                    .px_3p5()
                    .py_2p5()
                    .child(body_items),
            )
    }

    fn render_execution_dock(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let tasks = self.active_session_tasks();
        let subagents = self.active_session_subagents();
        let done = tasks.iter().filter(|t| t.status == "completed").count();
        let total = tasks.len();
        let has_active_tasks = total > 0 && done < total;
        let thread_running = self.is_active_thread_running();
        let has_running_sub = thread_running
            && subagents
                .iter()
                .any(|s| s.status == dive_proto::SubagentRunStatus::Running);
        let visible = self.execution_dock_tab.is_some()
            || has_running_sub
            || (thread_running && (!subagents.is_empty() || has_active_tasks));
        if !visible {
            return None;
        }

        let theme = self.theme();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let pct = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
        let active_item = tasks
            .iter()
            .find(|t| t.status == "in_progress")
            .or_else(|| tasks.iter().find(|t| t.status != "completed"));
        let is_task_active =
            thread_running && active_item.is_some_and(|i| i.status == "in_progress");
        let plan_selected = self.execution_dock_tab == Some(ExecutionDockTab::Plan);

        let header = if subagents.is_empty() {
            // Tasks-only mode: clean single-line Plan strip docked flush above composer.
            let headline = active_item
                .map(|i| i.content.clone())
                .unwrap_or_else(|| format!("All {total} tasks completed"));
            div()
                .id("execution-dock-plan-only")
                .w_full()
                .px_3()
                .py_1p5()
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(theme.row_hover)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.toggle_execution_dock_plan(cx)),
                )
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
                        .min_w_0()
                        .flex_1()
                        .gap_2()
                        .child(if done == total {
                            icon(Icon::CircleCheck, 13.0, theme.success).into_any_element()
                        } else if is_task_active {
                            icon_rotated(Icon::Loader, 13.0, theme.accent, spin_rad)
                                .into_any_element()
                        } else {
                            icon(Icon::CircleDashed, 13.0, theme.text_faint).into_any_element()
                        })
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(if is_task_active {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if done == total {
                                    rgb(theme.text_muted)
                                } else {
                                    rgb(theme.text)
                                })
                                .child(headline),
                        ),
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
                                .w(px(44.0))
                                .h(px(3.0))
                                .rounded_full()
                                .overflow_hidden()
                                .bg(rgb(theme.surface_raised))
                                .child(div().h_full().w(gpui::relative(pct)).rounded_full().bg(
                                    if done == total {
                                        rgb(theme.success)
                                    } else {
                                        rgb(theme.accent)
                                    },
                                )),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if done == total {
                                    rgb(theme.success)
                                } else {
                                    rgb(theme.text_muted)
                                })
                                .child(format!("{done}/{total}")),
                        )
                        .child(icon(
                            if plan_selected {
                                Icon::ChevronDown
                            } else {
                                Icon::ChevronRight
                            },
                            12.0,
                            theme.text_faint,
                        )),
                )
                .into_any_element()
        } else {
            // Unified flat single-bar: [Plan 3/6] | [◌ Agent A 24s ■] [◌ Agent B 18s ■] [✓ Agent C]
            let mut bar = div()
                .w_full()
                .px_2()
                .py_1p5()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5();

            if total > 0 {
                bar = bar
                    .child(
                        div()
                            .id("execution-dock-plan-pill")
                            .flex_shrink_0()
                            .px_2()
                            .py_1()
                            .rounded_lg()
                            .cursor_pointer()
                            .bg(if plan_selected {
                                rgb(theme.row_active)
                            } else {
                                rgba(0x00000000)
                            })
                            .border_1()
                            .border_color(if plan_selected {
                                rgb(theme.border_strong)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(move |s| {
                                s.bg(if plan_selected {
                                    rgb(theme.row_active)
                                } else {
                                    rgb(theme.row_hover)
                                })
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.toggle_execution_dock_plan(cx)),
                            )
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(if done == total {
                                icon(Icon::CircleCheck, 12.0, theme.success).into_any_element()
                            } else if is_task_active {
                                icon_rotated(Icon::Loader, 12.0, theme.accent, spin_rad)
                                    .into_any_element()
                            } else {
                                icon(Icon::CircleDashed, 12.0, theme.text_faint).into_any_element()
                            })
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if plan_selected {
                                        rgb(theme.text)
                                    } else {
                                        rgb(theme.text_secondary)
                                    })
                                    .child(format!("Plan {done}/{total}")),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(1.0))
                            .h(px(14.0))
                            .mx_0p5()
                            .bg(rgb(theme.border)),
                    );
            }

            for sub in &subagents {
                let cid = sub.child_thread_id;
                let selected = self.execution_dock_tab == Some(ExecutionDockTab::Subagent(cid));
                let is_running =
                    thread_running && sub.status == dive_proto::SubagentRunStatus::Running;
                let status_ic = match sub.status {
                    dive_proto::SubagentRunStatus::Running if thread_running => {
                        icon_rotated(Icon::Loader, 12.0, theme.accent, spin_rad).into_any_element()
                    }
                    dive_proto::SubagentRunStatus::Running => {
                        icon(Icon::Square, 9.5, theme.text_faint).into_any_element()
                    }
                    dive_proto::SubagentRunStatus::Completed => {
                        icon(Icon::CircleCheck, 12.0, theme.success).into_any_element()
                    }
                    dive_proto::SubagentRunStatus::Failed => {
                        icon(Icon::AlertTriangle, 12.0, theme.error).into_any_element()
                    }
                    dive_proto::SubagentRunStatus::Cancelled => {
                        icon(Icon::Square, 9.5, theme.text_faint).into_any_element()
                    }
                };
                let short_title = clip_one_line(&sub.task, 24);
                let elapsed = (sub.elapsed_ms > 0 || !is_running)
                    .then(|| format_subagent_elapsed_ms(sub.elapsed_ms));
                let open_target = sub.clone();
                let cancel_id = sub.subagent_id.clone();

                bar = bar.child(
                    div()
                        .id(SharedString::from(format!(
                            "execution-dock-sub-{}",
                            sub.subagent_id
                        )))
                        .max_w(px(230.0))
                        .px_2()
                        .py_1()
                        .rounded_lg()
                        .cursor_pointer()
                        .bg(if selected {
                            rgb(theme.row_active)
                        } else {
                            rgba(0x00000000)
                        })
                        .border_1()
                        .border_color(if selected {
                            rgb(theme.border_strong)
                        } else {
                            rgba(0x00000000)
                        })
                        .hover(move |s| {
                            s.bg(if selected {
                                rgb(theme.row_active)
                            } else {
                                rgb(theme.row_hover)
                            })
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.toggle_execution_dock_subagent(open_target.clone(), cx);
                            }),
                        )
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(div().flex_shrink_0().child(status_ic))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .font_weight(if selected || is_running {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if selected {
                                    rgb(theme.text)
                                } else if sub.status == dive_proto::SubagentRunStatus::Cancelled {
                                    rgb(theme.text_faint)
                                } else {
                                    rgb(theme.text_secondary)
                                })
                                .child(short_title),
                        )
                        .when_some(elapsed, |el, dur| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.0))
                                    .text_color(rgb(theme.text_faint))
                                    .child(dur),
                            )
                        })
                        .when(is_running, |el| {
                            el.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "execution-dock-stop-{}",
                                        sub.subagent_id
                                    )))
                                    .flex_shrink_0()
                                    .size(px(16.0))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(move |s| s.bg(rgb(theme.error_surface)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.cancel_subagent(cancel_id.clone(), cx);
                                        }),
                                    )
                                    .child(icon(Icon::Square, 7.5, theme.text_muted)),
                            )
                        }),
                );
            }
            bar.into_any_element()
        };

        let mut dock = div()
            .id("execution-dock-sheet")
            .w_full()
            .rounded_t_xl()
            .bg(rgb(theme.surface_overlay))
            .border_t_1()
            .border_l_1()
            .border_r_1()
            .border_color(rgb(theme.border_strong))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(header);

        match self.execution_dock_tab {
            Some(ExecutionDockTab::Plan) if !tasks.is_empty() => {
                let body_h = (tasks.len() as f32 * 24.0 + 18.0).min(210.0);
                let mut body = div()
                    .id("execution-dock-plan-scroll")
                    .w_full()
                    .h(px(body_h))
                    .overflow_y_scroll()
                    .restrict_scroll_to_axis()
                    .px_3p5()
                    .py_2()
                    .border_t_1()
                    .border_color(rgb(theme.border_subtle))
                    .flex()
                    .flex_col()
                    .gap_1();
                for item in &tasks {
                    let (ic, col, weight) = match item.status.as_str() {
                        "completed" => (
                            icon(Icon::CircleCheck, 12.5, theme.success).into_any_element(),
                            theme.text_faint,
                            FontWeight::NORMAL,
                        ),
                        "in_progress" if thread_running => (
                            icon_rotated(Icon::Loader, 12.5, theme.accent, spin_rad)
                                .into_any_element(),
                            theme.text,
                            FontWeight::MEDIUM,
                        ),
                        "in_progress" => (
                            icon(Icon::CircleDashed, 12.5, theme.text_muted).into_any_element(),
                            theme.text_secondary,
                            FontWeight::MEDIUM,
                        ),
                        _ => (
                            icon(Icon::CircleDashed, 12.5, theme.text_faint).into_any_element(),
                            theme.text_muted,
                            FontWeight::NORMAL,
                        ),
                    };
                    body = body.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_2()
                            .child(div().pt(px(2.0)).flex_shrink_0().child(ic))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.5))
                                    .line_height(px(18.0))
                                    .font_weight(weight)
                                    .text_color(rgb(col))
                                    .child(item.content.clone()),
                            ),
                    );
                }
                dock = dock.child(body);
            }
            Some(ExecutionDockTab::Subagent(cid)) => {
                if let Some(sub) = subagents.iter().find(|s| s.child_thread_id == cid) {
                    dock = dock.child(self.render_subagent_dock_body(sub, spin_rad, cx));
                }
            }
            _ => {}
        }

        Some(div().w_full().px_3p5().child(dock).into_any_element())
    }

    fn render_composer(&self, in_no_project: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let active_model = self.runtime_settings.active_model.clone();
        let effort = self.runtime_settings.reasoning_effort;
        let sandbox = self.runtime_settings.sandbox_mode;
        let (sb_icon, sb_icon_col, sb_text_col) = match sandbox {
            SandboxMode::ReadOnly => (Icon::Eye, theme.accent, theme.text_secondary),
            SandboxMode::WorktreeOnly => (Icon::Shield, theme.success, theme.text_muted),
            SandboxMode::FullAccess => (Icon::AlertTriangle, theme.warning, theme.warning),
        };
        let brand_color = provider_brand_color(self.active_provider());

        let active_stream = self.active_stream();
        let is_running = self.is_active_thread_running();
        let active_ctx_window = self
            .active_provider()
            .map(|p| p.resolve_context_window(&active_model))
            .unwrap_or_else(|| dive_proto::default_model_context_window(&active_model));
        let telemetry = compute_session_telemetry(&self.events, active_stream, active_ctx_window);
        let turns_lbl = if telemetry.turns == 1 {
            "turn"
        } else {
            "turns"
        };
        let steps_lbl = if telemetry.steps == 1 {
            "step"
        } else {
            "steps"
        };
        let pace_text = match telemetry.tok_per_sec {
            Some(tps) if tps > 0 => format!(
                "{} {} {} {} · {} tok/s",
                telemetry.turns, turns_lbl, telemetry.steps, steps_lbl, tps
            ),
            _ => format!(
                "{} {} {} {}",
                telemetry.turns, turns_lbl, telemetry.steps, steps_lbl
            ),
        };
        let usage_text = format!(
            "{} tok · Cache hit {}%",
            format_compact_tokens(telemetry.total_tokens),
            telemetry.cache_hit_pct
        );

        div()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .px_6()
            .pb_2p5()
            .pt_2()
            .flex()
            .flex_col()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .mx_auto()
                    .w_full()
                    .max_w(px(780.0))
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .when_some(self.render_execution_dock(cx), |el, dock| el.child(dock))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .rounded_xl()
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .px_4()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .when(
                                !self.pending_images.is_empty() || !self.pending_files.is_empty(),
                                |el| {
                                    let mut tray =
                                        div().flex().flex_row().flex_wrap().items_center().gap_2();
                                    for p in &self.pending_images {
                                        let pid = p.id;
                                        let preview = p.preview.clone();
                                        let p_zoom = p.preview.clone();
                                        let l_zoom = p.attachment.filename.clone();
                                        let label =
                                            l_zoom.clone().unwrap_or_else(|| "image".into());
                                        tray = tray.child(
                                            div()
                                                .relative()
                                                .size(px(62.0))
                                                .rounded_lg()
                                                .overflow_hidden()
                                                .bg(rgb(theme.input_bg))
                                                .border_1()
                                                .border_color(rgb(theme.border_strong))
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "pending-img-zoom-{pid}"
                                                        )))
                                                        .size_full()
                                                        .cursor_pointer()
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                this.lightbox_image = Some((
                                                                    p_zoom.clone(),
                                                                    l_zoom.clone(),
                                                                ));
                                                                cx.notify();
                                                            }),
                                                        )
                                                        .child(
                                                            img(preview)
                                                                .size_full()
                                                                .object_fit(ObjectFit::Cover),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "pending-img-rm-{pid}"
                                                        )))
                                                        .absolute()
                                                        .top(px(3.0))
                                                        .right(px(3.0))
                                                        .size(px(18.0))
                                                        .rounded_full()
                                                        .bg(rgba(0x0b0d12d8))
                                                        .hover(move |s| s.bg(rgb(theme.error)))
                                                        .cursor_pointer()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.remove_pending_image(pid, cx);
                                                            }),
                                                        )
                                                        .child(icon(Icon::X, 10.5, 0xffffff)),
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
                                                        .text_color(rgb(0xf3f4f6))
                                                        .child(label),
                                                ),
                                        );
                                    }
                                    for f in &self.pending_files {
                                        let fid = f.id;
                                        let name = f.attachment.filename.clone();
                                        let meta = format_file_size(f.attachment.size_bytes);
                                        tray = tray.child(
                                            div()
                                                .max_w(px(220.0))
                                                .h(px(40.0))
                                                .px_2p5()
                                                .rounded_lg()
                                                .bg(rgb(theme.input_bg))
                                                .border_1()
                                                .border_color(rgb(theme.border_strong))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_2()
                                                .child(icon(Icon::FileText, 15.0, theme.accent))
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
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(rgb(theme.text))
                                                                .child(name),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.0))
                                                                .text_color(rgb(theme.text_faint))
                                                                .child(meta),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "pending-file-rm-{fid}"
                                                        )))
                                                        .size(px(18.0))
                                                        .rounded_full()
                                                        .hover(move |s| s.bg(rgb(theme.error)))
                                                        .cursor_pointer()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.remove_pending_file(fid, cx);
                                                            }),
                                                        )
                                                        .child(icon(
                                                            Icon::X,
                                                            10.5,
                                                            theme.text_muted,
                                                        )),
                                                ),
                                        );
                                    }
                                    el.child(tray)
                                },
                            )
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
                                            .child({
                                                let attach_count = self.pending_images.len()
                                                    + self.pending_files.len();
                                                div()
                                                    .id("composer-attach-image-btn")
                                                    .flex_shrink_0()
                                                    .h(px(28.0))
                                                    .px_2()
                                                    .rounded_lg()
                                                    .bg(if attach_count > 0 {
                                                        rgb(theme.accent_surface)
                                                    } else {
                                                        rgba(0x00000000)
                                                    })
                                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_center()
                                                    .gap_1()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.open_image_picker(cx)
                                                        }),
                                                    )
                                                    .child(icon(
                                                        Icon::Paperclip,
                                                        15.0,
                                                        if attach_count > 0 {
                                                            theme.accent
                                                        } else {
                                                            theme.text_muted
                                                        },
                                                    ))
                                                    .when(attach_count > 0, |el| {
                                                        el.child(
                                                            div()
                                                                .text_size(px(11.0))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(rgb(theme.accent))
                                                                .child(format!("{attach_count}")),
                                                        )
                                                    })
                                            })
                                            .child(if in_no_project {
                                                div()
                                                    .id("composer-no-project-pill")
                                                    .flex_shrink_0()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_md()
                                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_xs()
                                                    .text_color(rgb(theme.text_muted))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.toggle_project_menu(cx)
                                                        }),
                                                    )
                                                    .child(icon(
                                                        if self.env_store.environments.len() > 1 {
                                                            if self.is_remote_active() {
                                                                Icon::Server
                                                            } else {
                                                                Icon::Laptop
                                                            }
                                                        } else {
                                                            Icon::MessageSquare
                                                        },
                                                        12.5,
                                                        theme.text_muted,
                                                    ))
                                                    .child(if self.env_store.environments.len() > 1 {
                                                        format!(
                                                            "{} · No Project",
                                                            self.env_display_name(
                                                                &self.active_env_id
                                                            )
                                                        )
                                                    } else {
                                                        "No Project".to_string()
                                                    })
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
                                                        rgb(if theme.is_dark {
                                                            0x2b1d0e
                                                        } else {
                                                            0xfef3c7
                                                        })
                                                    } else if self.composer_popover
                                                        == Some(ComposerPopover::Sandbox)
                                                    {
                                                        rgb(theme.row_active)
                                                    } else {
                                                        rgba(0x00000000)
                                                    })
                                                    .hover(move |s| {
                                                        s.bg(if full {
                                                            rgb(if theme.is_dark {
                                                                0x362411
                                                            } else {
                                                                0xfde68a
                                                            })
                                                        } else {
                                                            rgb(theme.row_hover)
                                                        })
                                                    })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_xs()
                                                    .font_weight(if full {
                                                        FontWeight::MEDIUM
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(rgb(sb_text_col))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, w, cx| {
                                                            this.toggle_composer_popover(
                                                                ComposerPopover::Sandbox,
                                                                w,
                                                                cx,
                                                            )
                                                        }),
                                                    )
                                                    .child(icon(sb_icon, 13.0, sb_icon_col))
                                                    .child(sandbox.label())
                                                    .into_any_element()
                                            })
                                            .when(!in_no_project, |el| {
                                                let active_t = self.active_thread_summary();
                                                let (is_wt, pill_label, is_draft) =
                                                    if let Some(t) = active_t {
                                                        let wt = t.is_isolated_worktree();
                                                        let lbl = if wt {
                                                            t.worktree_branch
                                                                .clone()
                                                                .or_else(|| {
                                                                    self.workspace_info
                                                                        .branch
                                                                        .clone()
                                                                })
                                                                .unwrap_or_else(|| {
                                                                    "Worktree".into()
                                                                })
                                                        } else {
                                                            "Local".into()
                                                        };
                                                        (wt, lbl, false)
                                                    } else {
                                                        match &self.draft_worktree_target {
                                                DraftWorktreeTarget::Local => {
                                                    (false, "Local".into(), true)
                                                }
                                                DraftWorktreeTarget::NewWorktree { base_ref } => {
                                                    let custom = self
                                                        .worktree_branch_input
                                                        .read(cx)
                                                        .text()
                                                        .trim()
                                                        .to_string();
                                                    let lbl = if !custom.is_empty() {
                                                        format!("Worktree · {custom}")
                                                    } else if let Some(b) = base_ref {
                                                        format!("Worktree · {b}")
                                                    } else {
                                                        "New worktree".into()
                                                    };
                                                    (true, lbl, true)
                                                }
                                                DraftWorktreeTarget::ExistingWorktree {
                                                    path,
                                                    branch,
                                                    ..
                                                } => {
                                                    let b = branch
                                                        .clone()
                                                        .or_else(|| {
                                                            std::path::Path::new(path)
                                                                .file_name()
                                                                .map(|n| {
                                                                    n.to_string_lossy().into_owned()
                                                                })
                                                        })
                                                        .unwrap_or_else(|| "worktree".into());
                                                    (true, format!("Worktree · {b}"), true)
                                                }
                                            }
                                                    };
                                                let wt_pop_open = self.composer_popover
                                                    == Some(ComposerPopover::Worktree);
                                                el.child(
                                            div()
                                                .id("composer-worktree-picker")
                                                .max_w(px(200.0))
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .bg(if wt_pop_open {
                                                    rgb(theme.row_active)
                                                } else if is_wt {
                                                    rgb(theme.accent_surface)
                                                } else {
                                                    rgba(0x00000000)
                                                })
                                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                .cursor_pointer()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .text_xs()
                                                .font_weight(if is_wt {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(if is_wt {
                                                    rgb(theme.accent)
                                                } else {
                                                    rgb(theme.text_muted)
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, w, cx| {
                                                        if is_draft {
                                                            this.toggle_composer_popover(
                                                                ComposerPopover::Worktree,
                                                                w,
                                                                cx,
                                                            );
                                                        } else {
                                                            this.workspace_worktrees_expanded =
                                                                true;
                                                            this.workspace_card_popover_open = true;
                                                            this.refresh_worktrees(cx);
                                                            cx.notify();
                                                        }
                                                    }),
                                                )
                                                .child(icon(
                                                    if is_wt {
                                                        Icon::GitBranch
                                                    } else {
                                                        Icon::Laptop
                                                    },
                                                    12.5,
                                                    if is_wt {
                                                        theme.accent
                                                    } else {
                                                        theme.text_muted
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .truncate()
                                                        .whitespace_nowrap()
                                                        .child(pill_label),
                                                )
                                                .when(is_draft, |e| {
                                                    e.child(icon(
                                                        Icon::ChevronDown,
                                                        11.0,
                                                        if is_wt {
                                                            theme.accent
                                                        } else {
                                                            theme.text_faint
                                                        },
                                                    ))
                                                }),
                                        )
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
                                                    .bg(
                                                        if self.composer_popover
                                                            == Some(ComposerPopover::ProviderModel)
                                                        {
                                                            rgb(theme.row_active)
                                                        } else {
                                                            rgba(0x00000000)
                                                        },
                                                    )
                                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, w, cx| {
                                                            this.toggle_composer_popover(
                                                                ComposerPopover::ProviderModel,
                                                                w,
                                                                cx,
                                                            )
                                                        }),
                                                    )
                                                    .child(icon(Icon::DiveMark, 14.5, brand_color))
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(theme.text))
                                                            .child(active_model),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                if effort == ReasoningEffort::Off {
                                                                    rgb(theme.text_faint)
                                                                } else {
                                                                    rgb(theme.text_muted)
                                                                },
                                                            )
                                                            .child(effort.label()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("composer-send-btn")
                                                    .flex_shrink_0()
                                                    .size(px(30.0))
                                                    .rounded_full()
                                                    .bg(if is_running {
                                                        rgb(0xef4444)
                                                    } else {
                                                        rgb(0x2563eb)
                                                    })
                                                    .hover(move |s| {
                                                        s.bg(if is_running {
                                                            rgb(0xdc2626)
                                                        } else {
                                                            rgb(0x3b82f6)
                                                        })
                                                    })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, w, cx| {
                                                            if this.is_active_thread_running() {
                                                                this.cancel_active_turn(cx);
                                                            } else {
                                                                let text = this
                                                                    .prompt_input
                                                                    .read(cx)
                                                                    .resolved_text();
                                                                this.handle_prompt_submit(
                                                                    text, w, cx,
                                                                );
                                                            }
                                                        }),
                                                    )
                                                    .child(if is_running {
                                                        icon(Icon::Square, 11.0, 0xffffff)
                                                    } else {
                                                        icon(Icon::ArrowUp, 15.0, 0xffffff)
                                                    }),
                                            ),
                                    ),
                            ),
                    ),
            )
            // Quiet harness telemetry bar directly beneath composer (intentionally low-contrast).
            .child(
                div()
                    .w_full()
                    .max_w(px(780.0))
                    .opacity(0.68)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_6()
                    .text_size(px(11.0))
                    .text_color(rgb(theme.text_faint))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(icon(Icon::Gauge, 12.5, theme.text_faint))
                            .child(pace_text),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(icon(Icon::Database, 12.5, theme.text_faint))
                            .child(usage_text),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(context_ring(
                                telemetry.context_pct as f32,
                                12.5,
                                theme.text_faint,
                            ))
                            .child(format!("{}%", telemetry.context_pct)),
                    ),
            )
    }

    fn collect_url_titles(&self) -> HashMap<String, String> {
        let mut map = self.url_title_cache.clone();
        let mut fetch_urls: HashMap<String, String> = HashMap::new();
        for ev in &self.events {
            match ev {
                ThreadEvent::ToolInvoked { call, .. } if call.name == "web_fetch" => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&call.arguments_json)
                        && let Some(u) = val.get("url").and_then(|v| v.as_str())
                    {
                        fetch_urls.insert(call.id.clone(), u.to_string());
                    }
                }
                ThreadEvent::ToolCompleted { result, .. } if !result.is_error => {
                    if result.name == "web_search" {
                        extract_url_titles_from_text(&result.output, &mut map);
                    } else if result.name == "web_fetch" {
                        if let Some(url) = fetch_urls.get(&result.tool_call_id)
                            && let Some(first) = result.output.lines().next()
                            && let Some(title) = first.trim().strip_prefix("# ")
                        {
                            let t = title.trim();
                            if !t.is_empty() {
                                map.entry(normalize_url_key(url))
                                    .or_insert_with(|| t.to_string());
                            }
                        }
                        extract_url_titles_from_text(&result.output, &mut map);
                    }
                }
                _ => {}
            }
        }
        map
    }

    fn text_select_context(&self, cx: &mut Context<Self>) -> TextSelectContext {
        let theme = self.theme();
        let mut bg: Hsla = rgb(theme.accent).into();
        bg.a = if theme.is_dark { 0.32 } else { 0.24 };
        let weak_session = cx.entity().downgrade();
        let weak_link = cx.entity().downgrade();
        let url_titles = std::rc::Rc::new(self.collect_url_titles());
        TextSelectContext {
            selection: self.text_selection.clone(),
            scroll_handle: self.scroll_handle.clone(),
            focus_handle: self.focus_handle.clone(),
            selection_bg: bg,
            is_dark: theme.is_dark,
            on_session_click: Some(std::rc::Rc::new(move |tid, app_cx| {
                let _ = weak_session.update(app_cx, |app, cx| app.select_thread(tid, cx));
            })),
            on_link_click: Some(std::rc::Rc::new(
                move |target, modifiers, window, app_cx| {
                    let target_owned = target.to_string();
                    let _ = weak_link.update(app_cx, |app, cx| {
                        app.open_link_with_modifiers(&target_owned, modifiers, window, cx);
                    });
                },
            )),
            url_titles,
        }
    }

    fn render_conversation_column(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        self.text_selection.begin_frame();
        // Trigger GPUI's `scroll_to_bottom` synchronously during `render()` right before `prepaint()`
        // consumes it in the same frame — eliminating the async-timer race that snapped user scrolls back.
        let should_follow_bottom = std::mem::take(&mut self.pending_scroll_to_bottom)
            || (self.auto_scroll_pinned
                && self.is_active_thread_running()
                && !self.is_user_actively_scrolling());
        if should_follow_bottom {
            self.scroll_handle.scroll_to_bottom();
        }
        let select_ctx = self.text_select_context(cx);
        let row_gap = if self.message_style == MessageStyle::Subtle {
            px(12.0)
        } else {
            px(18.0)
        };
        let mut scroll_col = div()
            .id("workspace-scroll")
            .track_scroll(&self.scroll_handle)
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, w, _| {
                let dy = ev.delta.pixel_delta(w.line_height()).y;
                if dy > px(0.5) {
                    this.last_user_scroll_at = Some(Instant::now());
                    if this.scroll_handle.max_offset().y > px(0.5) {
                        this.unpin_auto_scroll();
                    }
                } else if dy < px(-0.5) {
                    this.last_user_scroll_at = Some(Instant::now());
                    let max_y = this.scroll_handle.max_offset().y;
                    let scroll_top = (-this.scroll_handle.offset().y).clamp(px(0.0), max_y);
                    if max_y > px(1.0) && dy < px(-1.5) && scroll_top >= max_y - px(4.0) {
                        this.auto_scroll_pinned = true;
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.text_selection.clear() {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, w, cx| {
                let mut changed = false;
                if this.text_selection.is_dragging() {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        if this
                            .text_selection
                            .update_drag(ev.position, this.scroll_handle.offset())
                        {
                            changed = true;
                        }
                    } else if this.text_selection.end_drag() {
                        changed = true;
                    }
                }
                let next_hover = if this.text_selection.is_dragging() {
                    None
                } else {
                    this.text_selection.hovered_link(w)
                };
                if next_hover != this.hovered_link {
                    this.hovered_link = next_hover;
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _, cx| {
                    if this.text_selection.end_drag() {
                        cx.notify();
                    }
                }),
            )
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .px_10()
            .pt_6()
            .pb_10()
            .flex()
            .flex_col()
            .items_center()
            .gap(row_gap);

        let active_events: &[ThreadEvent] = &self.events;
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
                            .text_color(rgb(theme.text_muted))
                            .child(icon_rotated(Icon::Loader, 13.5, theme.accent, spin))
                            .child("Loading session..."),
                    )
                    .child(
                        div()
                            .w_full()
                            .p_3p5()
                            .rounded_lg()
                            .bg(rgb(theme.surface))
                            .opacity(pulse)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .h(px(10.0))
                                    .w(px(260.0))
                                    .rounded_full()
                                    .bg(rgb(theme.border_strong)),
                            )
                            .child(
                                div()
                                    .h(px(10.0))
                                    .w(px(180.0))
                                    .rounded_full()
                                    .bg(rgb(theme.border)),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .px_1()
                            .opacity(pulse)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .h(px(10.0))
                                    .w(px(460.0))
                                    .rounded_full()
                                    .bg(rgb(theme.border)),
                            )
                            .child(
                                div()
                                    .h(px(10.0))
                                    .w(px(390.0))
                                    .rounded_full()
                                    .bg(rgb(theme.border_subtle)),
                            ),
                    ),
            );
        } else if active_events.is_empty() && !self.is_active_thread_running() {
            if self.active_thread.is_none() {
                let proj_label = self.active_project().map(|p| p.name.clone());
                let is_no_proj = proj_label.is_none();
                let multi_env = self.env_store.environments.len() > 1;
                let env_label = self.env_display_name(&self.active_env_id);
                let env_is_remote = self.is_remote_active();
                let env_online = self.daemon_online;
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
                        .child(icon(Icon::DiveMark, 30.0, theme.accent))
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.text))
                                .child("What are you working on?"),
                        )
                        .child(
                            div()
                                .mt_1()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .when(multi_env, |el| {
                                    el.child(
                                        div()
                                            .id("empty-env-badge")
                                            .px_2p5()
                                            .py_1()
                                            .rounded_full()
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
                                            .text_color(rgb(theme.text_secondary))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.toggle_project_menu(cx)
                                                }),
                                            )
                                            .child(icon(
                                                if env_is_remote {
                                                    Icon::Server
                                                } else {
                                                    Icon::Laptop
                                                },
                                                12.5,
                                                theme.text_muted,
                                            ))
                                            .child(
                                                div()
                                                    .size(px(5.5))
                                                    .rounded_full()
                                                    .bg(rgb(if env_online {
                                                        theme.success
                                                    } else {
                                                        theme.text_faint
                                                    })),
                                            )
                                            .child(env_label)
                                            .child(icon(
                                                Icon::ChevronDown,
                                                11.0,
                                                theme.text_faint,
                                            )),
                                    )
                                })
                                .child(
                                    div()
                                        .id("empty-project-badge")
                                        .px_2p5()
                                        .py_1()
                                        .rounded_full()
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
                                        .text_color(rgb(theme.text_muted))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.toggle_project_menu(cx)
                                            }),
                                        )
                                        .child(icon(
                                            if is_no_proj {
                                                Icon::MessageSquare
                                            } else {
                                                Icon::Folder
                                            },
                                            12.5,
                                            if is_no_proj {
                                                theme.text_muted
                                            } else {
                                                theme.accent
                                            },
                                        ))
                                        .child(proj_label.unwrap_or_else(|| "No Project".into()))
                                        .child(icon(Icon::ChevronDown, 11.0, theme.text_faint)),
                                ),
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
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(theme.text_faint))
                                .child("No messages in this session yet."),
                        ),
                );
            }
        } else {
            enum WorkEntry<'a> {
                Thinking {
                    ev_idx: usize,
                    text: String,
                },
                Tool {
                    ev_idx: usize,
                    call: &'a ToolCall,
                    result: Option<&'a ToolResult>,
                },
            }
            enum FeedItem<'a> {
                Single(usize, &'a ThreadEvent),
                ToolGroup {
                    key_idx: usize,
                    entries: Vec<WorkEntry<'a>>,
                    first_ts: DateTime<Utc>,
                    last_ts: DateTime<Utc>,
                    last_brief: Option<String>,
                },
            }

            let is_streaming_here = self.is_active_thread_running();
            let skip_in_flight_tools_from =
                compute_active_turn_skip_from(active_events, is_streaming_here);
            let mut turn_started_ts: Option<DateTime<Utc>> = None;

            let mut feed: Vec<FeedItem<'_>> = Vec::new();
            for (idx, ev) in active_events.iter().enumerate() {
                if matches!(ev, ThreadEvent::SubagentUpdated { .. }) {
                    continue;
                }
                if let Some(skip_from) = skip_in_flight_tools_from
                    && idx >= skip_from
                    && matches!(
                        ev,
                        ThreadEvent::ToolInvoked { .. } | ThreadEvent::ToolCompleted { .. }
                    )
                {
                    continue;
                }
                match ev {
                    ThreadEvent::UserMessage { timestamp, .. } => {
                        turn_started_ts = Some(*timestamp);
                        feed.push(FeedItem::Single(idx, ev));
                    }
                    ThreadEvent::AssistantMessage { .. } => {
                        turn_started_ts = None;
                        feed.push(FeedItem::Single(idx, ev));
                    }
                    ThreadEvent::ToolInvoked {
                        call,
                        brief,
                        reasoning_content,
                        timestamp,
                        ..
                    } => {
                        if !matches!(feed.last(), Some(FeedItem::ToolGroup { .. })) {
                            feed.push(FeedItem::ToolGroup {
                                key_idx: idx,
                                entries: Vec::new(),
                                first_ts: turn_started_ts.unwrap_or(*timestamp),
                                last_ts: *timestamp,
                                last_brief: None,
                            });
                        }
                        if let Some(FeedItem::ToolGroup {
                            entries,
                            last_ts,
                            last_brief,
                            ..
                        }) = feed.last_mut()
                        {
                            *last_ts = *timestamp;
                            let rc = reasoning_content
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let br = brief.as_deref().map(str::trim).filter(|s| !s.is_empty());
                            if let Some(b) = br {
                                *last_brief = Some(clip_one_line(b, 120));
                            } else if let Some(r) = rc
                                && let Some(h) = extract_thinking_headline(r, 120)
                            {
                                *last_brief = Some(h);
                            }
                            let thought_text = match (rc, br) {
                                (Some(r), Some(b)) if r != b => Some(format!("{b}\n\n{r}")),
                                (Some(r), _) => Some(r.to_string()),
                                (None, Some(b)) => Some(b.to_string()),
                                (None, None) => None,
                            };
                            if let Some(text) = thought_text {
                                entries.push(WorkEntry::Thinking { ev_idx: idx, text });
                            }
                            entries.push(WorkEntry::Tool {
                                ev_idx: idx,
                                call,
                                result: None,
                            });
                        }
                    }
                    ThreadEvent::ToolCompleted {
                        result, timestamp, ..
                    } => {
                        if let Some(FeedItem::ToolGroup {
                            entries, last_ts, ..
                        }) = feed.last_mut()
                            && let Some(WorkEntry::Tool { result: slot, .. }) =
                                entries.iter_mut().rev().find(|e| {
                                    matches!(
                                        e,
                                        WorkEntry::Tool { call, result: None, .. }
                                            if call.id == result.tool_call_id
                                    )
                                })
                        {
                            *slot = Some(result);
                            *last_ts = *timestamp;
                            continue;
                        }
                        feed.push(FeedItem::Single(idx, ev));
                    }
                    _ => feed.push(FeedItem::Single(idx, ev)),
                }
            }

            let live_handoff_before_user = self
                .active_stream()
                .and_then(|s| s.live_handoff.as_ref())
                .filter(|notice| {
                    !self.events.iter().any(|ev| {
                        matches!(
                            ev,
                            ThreadEvent::ContextHandoff { handoff_id, .. }
                                if *handoff_id == notice.handoff_id
                        )
                    })
                });
            let last_user_event_idx = self
                .events
                .iter()
                .rposition(|e| matches!(e, ThreadEvent::UserMessage { .. }));

            for item in feed {
                match item {
                    FeedItem::Single(idx, ev) => {
                        if Some(idx) == last_user_event_idx
                            && let Some(notice) = live_handoff_before_user
                        {
                            scroll_col = scroll_col.child(
                                div()
                                    .w_full()
                                    .max_w(px(780.0))
                                    .min_w_0()
                                    .flex_shrink_0()
                                    .child(self.render_live_handoff_notice(notice)),
                            );
                            rendered_count += 1;
                        }
                        if let ThreadEvent::UserMessage {
                            content, images, ..
                        } = ev
                        {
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
                                .child(self.render_event(idx, ev, &select_ctx, cx)),
                        );
                        rendered_count += 1;
                    }
                    FeedItem::ToolGroup {
                        key_idx,
                        entries,
                        first_ts,
                        last_ts,
                        last_brief,
                    } => {
                        let work_items: Vec<WorkLogEntry<'_>> = entries
                            .into_iter()
                            .map(|e| match e {
                                WorkEntry::Thinking { ev_idx, text } => {
                                    WorkLogEntry::Thinking { ev_idx, text }
                                }
                                WorkEntry::Tool {
                                    ev_idx,
                                    call,
                                    result,
                                } => WorkLogEntry::Tool {
                                    ev_idx,
                                    call,
                                    result,
                                },
                            })
                            .collect();
                        let elapsed_secs =
                            (last_ts - first_ts).num_milliseconds().max(0) as f32 / 1000.0;
                        scroll_col = scroll_col.child(
                            div()
                                .w_full()
                                .max_w(px(780.0))
                                .min_w_0()
                                .flex_shrink_0()
                                .child(self.render_tool_group(
                                    key_idx,
                                    &work_items,
                                    elapsed_secs,
                                    last_brief.as_deref(),
                                    &select_ctx,
                                    cx,
                                )),
                        );
                        rendered_count += 1;
                    }
                }
            }
            if let Some(stream) = self.active_stream() {
                scroll_col = scroll_col.child(
                    div()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex_shrink_0()
                        .child(self.render_streaming_block(stream, &select_ctx, cx)),
                );
                rendered_count += 1;
            } else if let Some(pending) = self.render_pending_handoff_divider() {
                scroll_col = scroll_col.child(
                    div()
                        .w_full()
                        .max_w(px(780.0))
                        .min_w_0()
                        .flex_shrink_0()
                        .child(pending),
                );
                rendered_count += 1;
            }
        }

        let minimap = self.render_turn_minimap(&nav_turns, rendered_count, cx);
        let dock_card = self.workspace_card_can_dock() && self.workspace_card_pinned;
        let max_y = self.scroll_handle.max_offset().y;
        let scroll_top = -self.scroll_handle.offset().y;
        let show_jump_bottom =
            !self.auto_scroll_pinned && max_y > px(40.0) && scroll_top < max_y - px(48.0);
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
            .when(show_jump_bottom, |el| {
                el.child(
                    div()
                        .id("chat-jump-bottom")
                        .absolute()
                        .bottom(px(14.0))
                        .right(px(28.0))
                        .size(px(30.0))
                        .rounded_full()
                        .bg(rgb(theme.surface_overlay))
                        .border_1()
                        .border_color(rgb(theme.border_strong))
                        .shadow_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.auto_scroll_pinned = true;
                                this.pending_scroll_to_bottom = true;
                                cx.notify();
                            }),
                        )
                        .child(icon(Icon::ChevronDown, 14.0, theme.text_secondary)),
                )
            })
            .when_some(minimap, |el, rail| el.child(rail))
            .when_some(
                self.hovered_link
                    .as_ref()
                    .filter(|t| !t.starts_with("session:"))
                    .cloned(),
                |el, target| {
                    let is_web = target.starts_with("http://") || target.starts_with("https://");
                    let display_target = if is_web {
                        target
                            .strip_prefix("https://")
                            .or_else(|| target.strip_prefix("http://"))
                            .unwrap_or(&target)
                            .to_string()
                    } else {
                        shorten_home_path(target.strip_prefix("file://").unwrap_or(&target))
                    };
                    let hint = if is_web {
                        match (
                            self.appearance.link_open_target(),
                            self.appearance.cmd_click_inverts_link_target(),
                        ) {
                            (LinkOpenTarget::SidePanel, true) => {
                                Some("Side Panel · ⌘Click: Browser")
                            }
                            (LinkOpenTarget::SidePanel, false) => Some("Side Panel"),
                            (LinkOpenTarget::DefaultBrowser, true) => {
                                Some("Browser · ⌘Click: Side Panel")
                            }
                            (LinkOpenTarget::DefaultBrowser, false) => Some("Browser"),
                        }
                    } else {
                        None
                    };
                    el.child(
                        div()
                            .absolute()
                            .bottom(px(10.0))
                            .left(px(16.0))
                            .max_w(px(520.0))
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(theme.surface_overlay))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .shadow_md()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon(
                                if is_web { Icon::Globe } else { Icon::FileCode },
                                11.5,
                                theme.text_muted,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(rgb(theme.text_secondary))
                                    .child(display_target),
                            )
                            .when_some(hint, |e, h| {
                                e.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .text_color(rgb(theme.text_faint))
                                        .child(h),
                                )
                            }),
                    )
                },
            )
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
            active_set.insert(
                self.last_jumped_turn
                    .filter(|&t| t < nav_turns.len())
                    .unwrap_or(nav_turns.len() - 1),
            );
        }

        let hovered_preview = self.hovered_nav_turn.and_then(|ht| {
            nav_turns
                .iter()
                .find(|(_, t, _)| *t == ht)
                .map(|(_, t, l)| (*t, l.clone()))
        });

        let theme = self.theme();
        let mut ticks = div().flex().flex_col().items_start().gap(px(4.0));
        for &(ev_idx, turn_idx, _) in nav_turns {
            let hovered = self.hovered_nav_turn == Some(turn_idx);
            let active = active_set.contains(&turn_idx);
            let col = if hovered {
                rgb(theme.text)
            } else if active {
                rgb(theme.text_muted)
            } else {
                rgb(theme.border_strong)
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.jump_to_event_index(ev_idx, turn_idx, cx)
                        }),
                    )
                    .child(
                        div()
                            .w(if hovered { px(18.0) } else { px(14.0) })
                            .h(px(3.0))
                            .rounded(px(1.5))
                            .bg(col),
                    ),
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
                            .bg(rgb(theme.surface_overlay))
                            .border_1()
                            .border_color(rgb(theme.border_strong))
                            .shadow_lg()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.accent))
                                    .child(format!("#{}", turn_idx + 1)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(rgb(theme.text_secondary))
                                    .child(label),
                            ),
                    )
                }),
        )
    }

    fn tool_action_icon(name: &str) -> Icon {
        match name {
            "read_file" => Icon::Eye,
            "write_file" | "edit_file" | "multi_edit" => Icon::Pencil,
            "search_text" => Icon::Search,
            "web_search" | "web_fetch" => Icon::Globe,
            "list_dir" | "find_files" => Icon::Folder,
            "run_command" | "job_output" | "job_list" | "job_kill" => Icon::Terminal,
            "todo_write" => Icon::Check,
            "subagent" | "subagent_output" => Icon::Sparkles,
            _ => Icon::Hammer,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_reasoning_markdown_body(
        &self,
        id_prefix: &str,
        full_key: String,
        text: &str,
        select_ctx: &TextSelectContext,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
        let show_full = self.expanded_full_items.contains(&full_key);
        let (shown, total_lines, hidden) = if show_full {
            (text.to_string(), text.lines().count(), 0)
        } else {
            clip_text_head(text, THINKING_PREVIEW_LINES)
        };
        let stabilized = stabilize_streaming_markdown(&shown);
        let code_size = (self.appearance.config.code_font_size as f32 - 0.5).max(10.5);
        let md_el = render_markdown_compact(
            &format!("{id_prefix}-md"),
            &stabilized,
            theme,
            self.appearance.code_font(),
            code_size,
            select_ctx,
            cx,
        );
        let mut body = div()
            .w_full()
            .min_w_0()
            .pl(px(24.0))
            .pr_2()
            .py_1()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(md_el);
        if hidden > 0 {
            body = body.child(self.render_disclosure_pill(
                &format!("{id_prefix}-more"),
                full_key,
                format!("Show all {total_lines} lines (+{hidden} more)"),
                cx,
            ));
        } else if show_full && total_lines > THINKING_PREVIEW_LINES + 2 {
            body = body.child(self.render_disclosure_pill(
                &format!("{id_prefix}-less"),
                full_key,
                "Show less".into(),
                cx,
            ));
        }
        body.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_thinking_work_row(
        &self,
        row_id: &str,
        text: &str,
        expanded: bool,
        on_toggle: impl Fn(&mut Self, &gpui::MouseDownEvent, &mut Window, &mut Context<Self>) + 'static,
        select_ctx: &TextSelectContext,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
        let headline = extract_thinking_headline(text, 128).unwrap_or_else(|| "Thinking".into());
        let mut row = div().w_full().min_w_0().flex().flex_col().gap_1();
        row = row.child(
            div()
                .id(SharedString::from(format!("{row_id}-hdr")))
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .px_1p5()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(theme.row_hover)).text_color(rgb(theme.text)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev, w, cx| {
                        cx.stop_propagation();
                        on_toggle(this, ev, w, cx);
                    }),
                )
                .flex()
                .flex_row()
                .items_center()
                .gap_2p5()
                .text_xs()
                .whitespace_nowrap()
                .text_color(if expanded {
                    rgb(theme.text)
                } else {
                    rgb(theme.text_muted)
                })
                .child(icon(
                    Icon::Brain,
                    13.5,
                    if expanded {
                        theme.accent
                    } else {
                        theme.text_faint
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .whitespace_nowrap()
                        .child(headline),
                )
                .when(expanded, |el| {
                    el.child(icon(Icon::ChevronDown, 11.0, theme.text_faint))
                }),
        );
        if expanded {
            let full_key = format!("full-think:{row_id}");
            row = row
                .child(self.render_reasoning_markdown_body(row_id, full_key, text, select_ctx, cx));
        }
        row.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tool_work_row(
        &self,
        row_id: &str,
        call: &ToolCall,
        res: Option<&ToolResult>,
        expanded: bool,
        on_toggle: impl Fn(&mut Self, &gpui::MouseDownEvent, &mut Window, &mut Context<Self>) + 'static,
        select_ctx: &TextSelectContext,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
        let (verb, target) = describe_tool_call(call);
        let is_err = res.is_some_and(|r| r.is_error);
        let is_cmd = call.name == "run_command";
        let act_icon = if is_err {
            Icon::AlertTriangle
        } else {
            Self::tool_action_icon(&call.name)
        };
        let act_col = if is_err {
            theme.error
        } else if expanded {
            theme.accent
        } else {
            theme.text_faint
        };
        let code_font = SharedString::from(self.appearance.code_font().to_string());
        let code_size = (self.appearance.config.code_font_size as f32 - 0.5).max(10.5);

        let mut row = div().w_full().min_w_0().flex().flex_col().gap_1();
        let mut hdr = div()
            .id(SharedString::from(format!("{row_id}-hdr")))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .px_1p5()
            .py_0p5()
            .rounded_md()
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.row_hover)).text_color(rgb(theme.text)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev, w, cx| {
                    cx.stop_propagation();
                    on_toggle(this, ev, w, cx);
                }),
            )
            .flex()
            .flex_row()
            .items_center()
            .gap_2p5()
            .text_xs()
            .whitespace_nowrap()
            .child(icon(act_icon, 13.5, act_col));

        if is_cmd && !target.is_empty() {
            // T3 style: `>_ ls -la ~/.dive ...` directly on the row.
            hdr = hdr.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_color(if is_err {
                        rgb(theme.error)
                    } else if expanded {
                        rgb(theme.text)
                    } else {
                        rgb(theme.text_muted)
                    })
                    .child(target),
            );
        } else {
            hdr = hdr
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_err {
                            rgb(theme.error)
                        } else if expanded {
                            rgb(theme.text)
                        } else {
                            rgb(theme.text_secondary)
                        })
                        .child(verb),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .whitespace_nowrap()
                        .text_color(rgb(theme.text_muted))
                        .child(target),
                );
        }
        let diff_stats = summarize_tool_diff_stats(&call.name, &call.arguments_json);
        let add_badge_fg = if theme.is_dark { 0x86efac } else { 0x166534 };
        let rem_badge_fg = if theme.is_dark { 0xfca5a5 } else { 0x991b1b };
        if let Some((added, removed)) = diff_stats {
            if added > 0 {
                hdr = hdr.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(add_badge_fg))
                        .child(format!("+{added}")),
                );
            }
            if removed > 0 {
                hdr = hdr.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(rem_badge_fg))
                        .child(format!("-{removed}")),
                );
            }
        }
        if expanded {
            hdr = hdr.child(icon(Icon::ChevronDown, 11.0, theme.text_faint));
        }
        row = row.child(hdr);

        if expanded {
            let full_key = format!("full-tool:{row_id}");
            let show_full = self.expanded_full_items.contains(&full_key);
            let mut detail_body = div()
                .w_full()
                .min_w_0()
                .pl(px(24.0))
                .pr_1()
                .py_1()
                .flex()
                .flex_col()
                .gap_2();

            // Render native red/green diff cards for edit_file, multi_edit, and write_file.
            let mut rendered_diff_input = false;
            let parsed_args: serde_json::Value =
                serde_json::from_str(&call.arguments_json).unwrap_or(serde_json::Value::Null);
            match call.name.as_str() {
                "edit_file" => {
                    if let (Some(old_s), Some(new_s)) = (
                        parsed_args["old_string"].as_str(),
                        parsed_args["new_string"].as_str(),
                    ) {
                        let path = parsed_args["path"].as_str().map(ToOwned::to_owned);
                        let diff = compute_line_diff(path, old_s, new_s);
                        let total = diff.lines.len();
                        let cap = if show_full || total <= DIFF_PREVIEW_LINES + 4 {
                            None
                        } else {
                            Some(DIFF_PREVIEW_LINES)
                        };
                        detail_body = detail_body.child(render_diff_card(
                            &format!("{row_id}-edit"),
                            &diff,
                            theme,
                            self.appearance.code_font(),
                            code_size,
                            cap,
                            true,
                            Some(select_ctx),
                            cx,
                        ));
                        if let Some(shown) = cap {
                            detail_body = detail_body.child(self.render_disclosure_pill(
                                &format!("{row_id}-diff-more"),
                                full_key.clone(),
                                format!("Show all {total} diff lines (+{} more)", total - shown),
                                cx,
                            ));
                        } else if show_full && total > DIFF_PREVIEW_LINES + 4 {
                            detail_body = detail_body.child(self.render_disclosure_pill(
                                &format!("{row_id}-diff-less"),
                                full_key.clone(),
                                "Show less".into(),
                                cx,
                            ));
                        }
                        rendered_diff_input = true;
                    }
                }
                "multi_edit" => {
                    if let Some(edits) = parsed_args["edits"].as_array() {
                        let mut total_lines = 0usize;
                        for (e_idx, item) in edits.iter().enumerate() {
                            if let (Some(old_s), Some(new_s)) =
                                (item["old_string"].as_str(), item["new_string"].as_str())
                            {
                                let path = item["path"].as_str().map(ToOwned::to_owned);
                                let diff = compute_line_diff(path, old_s, new_s);
                                total_lines += diff.lines.len();
                                let cap = if show_full || diff.lines.len() <= 24 {
                                    None
                                } else {
                                    Some(20)
                                };
                                detail_body = detail_body.child(render_diff_card(
                                    &format!("{row_id}-me-{e_idx}"),
                                    &diff,
                                    theme,
                                    self.appearance.code_font(),
                                    code_size,
                                    cap,
                                    true,
                                    Some(select_ctx),
                                    cx,
                                ));
                            }
                        }
                        if !show_full && total_lines > 24 {
                            detail_body = detail_body.child(self.render_disclosure_pill(
                                &format!("{row_id}-me-more"),
                                full_key.clone(),
                                format!("Expand all {total_lines} diff lines"),
                                cx,
                            ));
                        } else if show_full && total_lines > 24 {
                            detail_body = detail_body.child(self.render_disclosure_pill(
                                &format!("{row_id}-me-less"),
                                full_key.clone(),
                                "Show less".into(),
                                cx,
                            ));
                        }
                        rendered_diff_input = true;
                    }
                }
                "write_file" => {
                    if let Some(content) = parsed_args["content"].as_str() {
                        let path = parsed_args["path"].as_str().map(ToOwned::to_owned);
                        let diff = compute_added_file_diff(path, content);
                        let total = diff.lines.len();
                        let cap = if show_full || total <= DIFF_PREVIEW_LINES + 4 {
                            None
                        } else {
                            Some(DIFF_PREVIEW_LINES)
                        };
                        detail_body = detail_body.child(render_diff_card(
                            &format!("{row_id}-write"),
                            &diff,
                            theme,
                            self.appearance.code_font(),
                            code_size,
                            cap,
                            true,
                            Some(select_ctx),
                            cx,
                        ));
                        if let Some(shown) = cap {
                            detail_body = detail_body.child(self.render_disclosure_pill(
                                &format!("{row_id}-w-more"),
                                full_key.clone(),
                                format!("Show all {total} lines (+{} more)", total - shown),
                                cx,
                            ));
                        } else if show_full && total > DIFF_PREVIEW_LINES + 4 {
                            detail_body = detail_body.child(self.render_disclosure_pill(
                                &format!("{row_id}-w-less"),
                                full_key.clone(),
                                "Show less".into(),
                                cx,
                            ));
                        }
                        rendered_diff_input = true;
                    }
                }
                "todo_write" => {
                    let items = parse_todo_write_args(&call.arguments_json);
                    if !items.is_empty() {
                        let done = items.iter().filter(|i| i.status == "completed").count();
                        let total = items.len();
                        let pct = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
                        let mut card = div()
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(theme.surface))
                            .border_1()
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
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.text_muted))
                                            .child("Task checklist"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .w(px(40.0))
                                                    .h(px(2.5))
                                                    .rounded_full()
                                                    .overflow_hidden()
                                                    .bg(rgb(theme.surface_raised))
                                                    .child(
                                                        div()
                                                            .h_full()
                                                            .w(gpui::relative(pct))
                                                            .rounded_full()
                                                            .bg(if done == total {
                                                                rgb(theme.success)
                                                            } else {
                                                                rgb(theme.accent)
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if done == total {
                                                        rgb(theme.success)
                                                    } else {
                                                        rgb(theme.text_muted)
                                                    })
                                                    .child(format!("{done}/{total}")),
                                            ),
                                    ),
                            );
                        for item in &items {
                            let (ic, col, weight) = match item.status.as_str() {
                                "completed" => (
                                    icon(Icon::CircleCheck, 11.5, theme.success).into_any_element(),
                                    theme.text_faint,
                                    FontWeight::NORMAL,
                                ),
                                "in_progress" => (
                                    icon(Icon::Loader, 11.5, theme.accent).into_any_element(),
                                    theme.text,
                                    FontWeight::MEDIUM,
                                ),
                                _ => (
                                    icon(Icon::CircleDashed, 11.5, theme.text_faint)
                                        .into_any_element(),
                                    theme.text_muted,
                                    FontWeight::NORMAL,
                                ),
                            };
                            card = card.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_start()
                                    .gap_1p5()
                                    .child(div().pt(px(1.5)).flex_shrink_0().child(ic))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(11.5))
                                            .font_weight(weight)
                                            .text_color(rgb(col))
                                            .child(item.content.clone()),
                                    ),
                            );
                        }
                        detail_body = detail_body.child(card);
                        rendered_diff_input = true;
                    }
                }
                "subagent" | "subagent_output" => {
                    let matched_sub = {
                        let subs = self.active_session_subagents();
                        let explicit_id = parsed_args["subagent_id"].as_str().map(str::to_string);
                        let out_id = res.and_then(|r| {
                            r.output
                                .strip_prefix("[subagent ")
                                .or_else(|| r.output.strip_prefix("Started background subagent "))
                                .and_then(|rest| rest.split_whitespace().next())
                                .filter(|tok| tok.starts_with("sub-"))
                                .map(str::to_string)
                        });
                        let target_id = explicit_id.or(out_id);
                        if let Some(ref sid) = target_id {
                            subs.into_iter().find(|s| &s.subagent_id == sid)
                        } else if let Some(task_arg) = parsed_args["task"].as_str() {
                            let prefix: String = task_arg.trim().chars().take(40).collect();
                            subs.into_iter()
                                .find(|s| !prefix.is_empty() && s.task.starts_with(&prefix))
                        } else {
                            None
                        }
                    };
                    if let Some(sub) = matched_sub {
                        let open_sub = sub.clone();
                        let sub_running = sub.status == dive_proto::SubagentRunStatus::Running;
                        let st_col = match sub.status {
                            dive_proto::SubagentRunStatus::Running => theme.accent,
                            dive_proto::SubagentRunStatus::Completed => theme.success,
                            dive_proto::SubagentRunStatus::Failed => theme.error,
                            dive_proto::SubagentRunStatus::Cancelled => theme.text_muted,
                        };
                        let meta = format!(
                            "{} · {} steps · {}",
                            if sub_running {
                                "Running"
                            } else {
                                subagent_status_label(sub.status)
                            },
                            sub.steps,
                            format_subagent_elapsed_ms(sub.elapsed_ms)
                        );
                        detail_body = detail_body.child(
                            div()
                                .id(SharedString::from(format!("{row_id}-open-dock-sub")))
                                .w_full()
                                .min_w_0()
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(rgb(theme.surface))
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_execution_dock_subagent(open_sub.clone(), cx);
                                    }),
                                )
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
                                        .gap_2()
                                        .child(icon(Icon::Sparkles, 12.0, st_col))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.text))
                                                .child(sub.task.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(px(11.0))
                                                .text_color(rgb(theme.text_faint))
                                                .child(meta),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_size(px(11.0))
                                        .text_color(rgb(theme.text_muted))
                                        .child("Open")
                                        .child(icon(Icon::ArrowRight, 10.5, theme.text_muted)),
                                ),
                        );
                    }
                }
                _ => {}
            }

            if !rendered_diff_input && let Some(cmd_text) = format_tool_input_preview(call) {
                let (shown_cmd, total_cmd, hidden_cmd) = if show_full {
                    (cmd_text.clone(), cmd_text.lines().count(), 0)
                } else {
                    clip_text_head(&cmd_text, 12)
                };
                if is_cmd {
                    let cmd_plain = SharedString::from(shown_cmd.clone());
                    let cmd_styled = highlight_code(&shown_cmd, "bash", theme.is_dark);
                    detail_body = detail_body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(theme.code_bg))
                            .border_1()
                            .border_color(rgb(theme.border_subtle))
                            .font_family(code_font.clone())
                            .text_size(px(code_size))
                            .text_color(rgb(theme.code_fg))
                            .child(select_ctx.wrap_styled(
                                SharedString::from(format!("{row_id}-in")),
                                cmd_styled,
                                cmd_plain,
                            )),
                    );
                } else {
                    detail_body =
                        detail_body.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgb(theme.code_bg))
                                .border_1()
                                .border_color(rgb(theme.border_subtle))
                                .font_family(code_font.clone())
                                .text_size(px(code_size))
                                .text_color(rgb(theme.text_muted))
                                .child(select_ctx.wrap_plain(
                                    SharedString::from(format!("{row_id}-in")),
                                    shown_cmd,
                                )),
                        );
                }
                if hidden_cmd > 0 {
                    detail_body = detail_body.child(self.render_disclosure_pill(
                        &format!("{row_id}-in-more"),
                        full_key.clone(),
                        format!("Show full input ({total_cmd} lines)"),
                        cx,
                    ));
                }
            }

            if let Some(r) = res
                && !(call.name == "todo_write" && rendered_diff_input && !r.is_error)
            {
                let output_text = if r.output.trim().is_empty() {
                    "(no output)".to_string()
                } else {
                    r.output.clone()
                };
                if !r.is_error && looks_like_unified_diff(&output_text) {
                    let diff = parse_unified_diff(None, &output_text);
                    let total = diff.lines.len();
                    let cap = if show_full || total <= DIFF_PREVIEW_LINES + 4 {
                        None
                    } else {
                        Some(DIFF_PREVIEW_LINES)
                    };
                    detail_body = detail_body.child(render_diff_card(
                        &format!("{row_id}-outdiff"),
                        &diff,
                        theme,
                        self.appearance.code_font(),
                        code_size,
                        cap,
                        true,
                        Some(select_ctx),
                        cx,
                    ));
                    if let Some(shown) = cap {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-od-more"),
                            full_key.clone(),
                            format!("Show all {total} diff lines (+{} more)", total - shown),
                            cx,
                        ));
                    } else if show_full && total > DIFF_PREVIEW_LINES + 4 {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-od-less"),
                            full_key.clone(),
                            "Show less".into(),
                            cx,
                        ));
                    }
                } else if !r.is_error
                    && (matches!(call.name.as_str(), "subagent" | "subagent_output")
                        || (call.name != "run_command"
                            && call.name != "read_file"
                            && output_text.contains("```")))
                {
                    let (shown_out, total_out, hidden_out) = if show_full {
                        (output_text.clone(), output_text.lines().count(), 0)
                    } else {
                        clip_text_head(&output_text, THINKING_PREVIEW_LINES)
                    };
                    let stabilized = stabilize_streaming_markdown(&shown_out);
                    let md_el = render_markdown_compact(
                        &format!("{row_id}-outmd"),
                        &stabilized,
                        theme,
                        self.appearance.code_font(),
                        code_size,
                        select_ctx,
                        cx,
                    );
                    detail_body = detail_body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(rgb(theme.border_subtle))
                            .child(md_el),
                    );
                    if hidden_out > 0 {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-out-more"),
                            full_key.clone(),
                            format!("Show all {total_out} lines (+{hidden_out} more)"),
                            cx,
                        ));
                    } else if show_full && total_out > THINKING_PREVIEW_LINES + 2 {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-out-less"),
                            full_key.clone(),
                            "Show less".into(),
                            cx,
                        ));
                    }
                } else if !r.is_error && call.name == "read_file" {
                    let file_path = parsed_args["path"].as_str().unwrap_or("");
                    let lang = lang_from_path(file_path);
                    let (shown_out, total_out, hidden_out) = if show_full {
                        (output_text.clone(), output_text.lines().count(), 0)
                    } else {
                        clip_text_head_tail(
                            &output_text,
                            OUTPUT_HEAD_PREVIEW_LINES,
                            OUTPUT_TAIL_PREVIEW_LINES,
                        )
                    };
                    let header = if file_path.is_empty() {
                        None
                    } else {
                        Some(file_path)
                    };
                    detail_body = detail_body.child(render_code_card(
                        &format!("{row_id}-read"),
                        lang,
                        header,
                        &shown_out,
                        theme,
                        self.appearance.code_font(),
                        code_size,
                        select_ctx,
                        cx,
                    ));
                    if hidden_out > 0 {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-out-more"),
                            full_key.clone(),
                            format!("Show full file ({total_out} lines, +{hidden_out} hidden)"),
                            cx,
                        ));
                    } else if show_full
                        && total_out > OUTPUT_HEAD_PREVIEW_LINES + OUTPUT_TAIL_PREVIEW_LINES + 2
                    {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-out-less"),
                            full_key.clone(),
                            "Show less".into(),
                            cx,
                        ));
                    }
                } else if !rendered_diff_input || r.is_error {
                    let (shown_out, total_out, hidden_out) = if show_full {
                        (output_text.clone(), output_text.lines().count(), 0)
                    } else {
                        clip_text_head_tail(
                            &output_text,
                            OUTPUT_HEAD_PREVIEW_LINES,
                            OUTPUT_TAIL_PREVIEW_LINES,
                        )
                    };
                    detail_body = detail_body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(if r.is_error {
                                rgb(theme.error)
                            } else {
                                rgb(theme.border_subtle)
                            })
                            .font_family(code_font)
                            .text_size(px(code_size))
                            .text_color(if r.is_error {
                                rgb(theme.error)
                            } else {
                                rgb(theme.text_secondary)
                            })
                            .child(select_ctx.wrap_plain(
                                SharedString::from(format!("{row_id}-out")),
                                shown_out,
                            )),
                    );
                    if hidden_out > 0 {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-out-more"),
                            full_key.clone(),
                            format!("Show full output ({total_out} lines, +{hidden_out} hidden)"),
                            cx,
                        ));
                    } else if show_full
                        && total_out > OUTPUT_HEAD_PREVIEW_LINES + OUTPUT_TAIL_PREVIEW_LINES + 2
                    {
                        detail_body = detail_body.child(self.render_disclosure_pill(
                            &format!("{row_id}-out-less"),
                            full_key.clone(),
                            "Show less".into(),
                            cx,
                        ));
                    }
                } else {
                    // For successful diff edits, show the terse confirmation line beneath the diff card.
                    detail_body = detail_body.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(theme.text_faint))
                            .child(output_text),
                    );
                }
            } else {
                detail_body = detail_body.child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_faint))
                        .child("Running..."),
                );
            }
            row = row.child(detail_body);
        }
        row.into_any_element()
    }

    fn render_tool_group(
        &self,
        key_idx: usize,
        entries: &[WorkLogEntry<'_>],
        elapsed_secs: f32,
        last_brief: Option<&str>,
        select_ctx: &TextSelectContext,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
        // Finished work groups stay collapsed until explicitly opened; inner entries also toggle independently.
        let expanded = self.expanded_items.contains(&key_idx);
        let (summary, _failed) = summarize_tool_calls(entries.iter().filter_map(|e| match e {
            WorkLogEntry::Tool { call, result, .. } => Some((*call, *result)),
            WorkLogEntry::Thinking { .. } => None,
        }));
        let worked_prefix = (elapsed_secs >= 1.0)
            .then(|| format!("Worked for {}", format_elapsed_compact(elapsed_secs)));

        let mut col = div().w_full().min_w_0().px_1().flex().flex_col().gap_1p5();

        // Single-line T3-style work group header: [▸/▾] [🔨] Worked for 1m 36s · Ran 5 commands...
        col = col.child(
            div()
                .id(SharedString::from(format!("tool-group-{key_idx}")))
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .py_0p5()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_item_expanded(key_idx, cx);
                    }),
                )
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_xs()
                .whitespace_nowrap()
                .text_color(rgb(theme.text_muted))
                .hover(move |s| s.text_color(rgb(theme.text)))
                .child(icon(
                    if expanded {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    },
                    12.0,
                    theme.text_faint,
                ))
                .child(icon(Icon::Hammer, 12.5, theme.text_faint))
                .when_some(worked_prefix, |el, w| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.text_secondary))
                            .child(w),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(theme.text_faint))
                            .child("·"),
                    )
                })
                .child(div().flex_shrink_0().whitespace_nowrap().child(summary))
                .when(!expanded, |el| {
                    el.when_some(last_brief, |e, brief_text| {
                        e.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .whitespace_nowrap()
                                .text_color(rgb(theme.text_faint))
                                .child(format!("· {brief_text}")),
                        )
                    })
                }),
        );

        if expanded {
            let full_key = format!("full-wg:{key_idx}");
            let show_all = self.expanded_full_items.contains(&full_key);
            let total = entries.len();
            let hidden_head = if !show_all && total > WORK_GROUP_TAIL_PREVIEW + 2 {
                total - WORK_GROUP_TAIL_PREVIEW
            } else {
                0
            };
            let mut list = div()
                .w_full()
                .min_w_0()
                .pl(px(18.0))
                .flex()
                .flex_col()
                .gap_1();

            if hidden_head > 0 {
                list = list.child(self.render_disclosure_pill(
                    &format!("wg-earlier-{key_idx}"),
                    full_key.clone(),
                    format!("Show {hidden_head} earlier steps ({total} total)"),
                    cx,
                ));
            } else if show_all && total > WORK_GROUP_TAIL_PREVIEW + 2 {
                list = list.child(self.render_disclosure_pill(
                    &format!("wg-compact-{key_idx}"),
                    full_key.clone(),
                    format!("Show latest {WORK_GROUP_TAIL_PREVIEW} steps"),
                    cx,
                ));
            }

            for (pos, entry) in entries.iter().enumerate().skip(hidden_head) {
                match entry {
                    WorkLogEntry::Thinking { ev_idx, text } => {
                        let thinking_key = 2_000_000 + ev_idx;
                        let item_open = self.expanded_items.contains(&thinking_key);
                        list = list.child(self.render_thinking_work_row(
                            &format!("wg-{key_idx}-think-{ev_idx}-{pos}"),
                            text,
                            item_open,
                            move |this, _, _, cx| this.toggle_item_expanded(thinking_key, cx),
                            select_ctx,
                            cx,
                        ));
                    }
                    WorkLogEntry::Tool {
                        ev_idx,
                        call,
                        result,
                    } => {
                        let detail_key = 1_000_000 + ev_idx;
                        let item_open = self.expanded_items.contains(&detail_key);
                        list = list.child(self.render_tool_work_row(
                            &format!("wg-{key_idx}-tool-{ev_idx}-{pos}"),
                            call,
                            *result,
                            item_open,
                            move |this, _, _, cx| this.toggle_item_expanded(detail_key, cx),
                            select_ctx,
                            cx,
                        ));
                    }
                }
            }
            col = col.child(list);
        }

        col.into_any_element()
    }

    fn render_streaming_block(
        &self,
        stream: &ActiveStreamState,
        select_ctx: &TextSelectContext,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let elapsed_s = stream.started_at.elapsed().as_secs_f32();
        let t = self.anim_epoch.elapsed().as_secs_f32();

        let reasoning_shown = take_chars(&stream.reasoning_full, stream.reasoning_shown_chars);
        let content_shown = take_chars(&stream.content_full, stream.content_shown_chars);
        let trimmed_start = content_shown.trim_start();
        let looks_like_block_md = trimmed_start.starts_with('#')
            || trimmed_start.starts_with("- ")
            || trimmed_start.starts_with("* ")
            || trimmed_start.starts_with("> ")
            || trimmed_start.starts_with("```")
            || trimmed_start.starts_with('|');
        // Hold short single-line pre-tool narration inline in `text_xs()` so no mismatched font pops mid-work.
        let holding_brief = !content_shown.is_empty()
            && !looks_like_block_md
            && !content_shown.contains('\n')
            && content_shown.chars().count() < 120
            && (!stream.live_tools.is_empty() || self.active_session_project_label().is_some());
        let is_answering = !content_shown.is_empty() && !holding_brief;
        let running_tool = stream
            .live_tools
            .iter()
            .rev()
            .find(|lt| lt.result.is_none());
        let elapsed_fmt = format_elapsed_compact(elapsed_s);

        let mut col = div().w_full().min_w_0().flex().flex_col().gap_2().px_1();

        if !is_answering {
            let work_open = stream.live_work_expanded;
            let (summary_opt, _failed_count) = if !stream.live_tools.is_empty() {
                let (s, f) = summarize_tool_calls(
                    stream
                        .live_tools
                        .iter()
                        .map(|lt| (&lt.call, lt.result.as_ref())),
                );
                (Some(s), f)
            } else {
                (None, 0)
            };

            // T3-style live working header (`Working for 1m 36s`).
            col = col.child(
                div()
                    .id("live-working-header")
                    .w_full()
                    .py_0p5()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_live_work_expanded(cx);
                        }),
                    )
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .hover(move |s| s.text_color(rgb(theme.text)))
                    .child(icon(
                        if work_open {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        },
                        12.0,
                        theme.text_faint,
                    ))
                    .child(format!("Working for {elapsed_fmt}"))
                    .when(!work_open, |el| {
                        el.when_some(summary_opt, |e, s| {
                            e.child(
                                div()
                                    .text_color(rgb(theme.text_faint))
                                    .child(format!("· {s}")),
                            )
                        })
                    }),
            );

            // Chronological interleaved thinking & command rows rendered directly in the single
            // outer conversation scroll flow (zero nested vertical scroll traps).
            if work_open && !stream.live_entries.is_empty() {
                let full_key = "full-live-work".to_string();
                let show_all = self.expanded_full_items.contains(&full_key);
                let total = stream.live_entries.len();
                let hidden_head = if !show_all && total > WORK_GROUP_TAIL_PREVIEW + 2 {
                    total - WORK_GROUP_TAIL_PREVIEW
                } else {
                    0
                };
                let mut entries_list = div()
                    .w_full()
                    .min_w_0()
                    .pl(px(18.0))
                    .flex()
                    .flex_col()
                    .gap_1();

                if hidden_head > 0 {
                    entries_list = entries_list.child(self.render_disclosure_pill(
                        "live-work-earlier",
                        full_key.clone(),
                        format!("Show {hidden_head} earlier steps ({total} total)"),
                        cx,
                    ));
                } else if show_all && total > WORK_GROUP_TAIL_PREVIEW + 2 {
                    entries_list = entries_list.child(self.render_disclosure_pill(
                        "live-work-compact",
                        full_key.clone(),
                        format!("Show latest {WORK_GROUP_TAIL_PREVIEW} steps"),
                        cx,
                    ));
                }

                for entry in stream.live_entries.iter().skip(hidden_head) {
                    match entry {
                        LiveWorkEntry::Thinking { id, text } => {
                            let entry_id = *id;
                            let open = stream.expanded_live_entries.contains(&entry_id);
                            entries_list = entries_list.child(self.render_thinking_work_row(
                                &format!("live-think-{entry_id}"),
                                text,
                                open,
                                move |this, _, _, cx| {
                                    this.toggle_live_entry_expanded(entry_id, cx);
                                },
                                select_ctx,
                                cx,
                            ));
                        }
                        LiveWorkEntry::Tool { id, tool_idx } => {
                            let Some(lt) = stream.live_tools.get(*tool_idx) else {
                                continue;
                            };
                            let entry_id = *id;
                            let open = stream.expanded_live_entries.contains(&entry_id);
                            entries_list = entries_list.child(self.render_tool_work_row(
                                &format!("live-tool-{entry_id}"),
                                &lt.call,
                                lt.result.as_ref(),
                                open,
                                move |this, _, _, cx| {
                                    this.toggle_live_entry_expanded(entry_id, cx);
                                },
                                select_ctx,
                                cx,
                            ));
                        }
                    }
                }
                col = col.child(entries_list);
            }

            // Active shimmering current operation row (`>_ cmd...` or `🧠 Thinking`)
            let (act_icon, shimmer_label) = if let Some(rt) = running_tool {
                let (verb, target) = describe_tool_call(&rt.call);
                let label = if target.is_empty() {
                    verb
                } else if rt.call.name == "run_command" {
                    clip_one_line(&target, 84)
                } else {
                    clip_one_line(&format!("{verb} {target}"), 84)
                };
                (Self::tool_action_icon(&rt.call.name), label)
            } else if holding_brief {
                (Icon::Brain, clip_one_line(&content_shown, 84))
            } else {
                (Icon::Brain, "Thinking".to_string())
            };
            col = col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .px_1p5()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .whitespace_nowrap()
                    .child(icon(act_icon, 13.0, theme.text_muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .whitespace_nowrap()
                            .child(shimmer_text(
                                &shimmer_label,
                                t,
                                theme.text_muted,
                                theme.text,
                            )),
                    ),
            );
        } else {
            // Final answer streaming: compact summary above + bounded scrollable reasoning + streaming Markdown.
            if !stream.live_tools.is_empty() {
                let (summary, _failed) = summarize_tool_calls(
                    stream
                        .live_tools
                        .iter()
                        .map(|lt| (&lt.call, lt.result.as_ref())),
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
                        .text_color(rgb(theme.text_muted))
                        .child(icon(Icon::Hammer, 12.5, theme.text_faint))
                        .when(elapsed_s >= 1.0, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text_secondary))
                                    .child(format!("Worked for {elapsed_fmt}")),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(rgb(theme.text_faint))
                                    .child("·"),
                            )
                        })
                        .child(div().flex_shrink_0().whitespace_nowrap().child(summary)),
                );
            }
            if !reasoning_shown.is_empty() {
                let expanded = stream.reasoning_expanded;
                col = col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .id("live-reasoning-toggle")
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_live_reasoning_expanded(cx);
                                    }),
                                )
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(theme.text_faint))
                                .hover(move |s| s.text_color(rgb(theme.text_muted)))
                                .child(icon(
                                    if expanded {
                                        Icon::ChevronDown
                                    } else {
                                        Icon::ChevronRight
                                    },
                                    12.0,
                                    theme.text_faint,
                                ))
                                .child(icon(Icon::Brain, 12.0, theme.text_faint))
                                .child(format!("Thought for {elapsed_fmt}")),
                        )
                        .when(expanded, |el| {
                            el.child(self.render_reasoning_markdown_body(
                                "stream-reason-ans",
                                "full-stream-reason".to_string(),
                                &reasoning_shown,
                                select_ctx,
                                cx,
                            ))
                        }),
                );
            }

            let stabilized = stabilize_streaming_markdown(&content_shown);
            let md_el = render_markdown(
                "stream-md",
                &stabilized,
                theme,
                self.appearance.code_font(),
                self.appearance.config.code_font_size as f32,
                select_ctx,
                cx,
            );
            col = col.child(if self.message_style == MessageStyle::Standard {
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .p_4()
                    .rounded_xl()
                    .bg(rgb(theme.surface))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.text_muted))
                            .child("Assistant"),
                    )
                    .child(md_el)
            } else {
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(md_el)
            });
        }
        col
    }

    fn is_local_author(&self, author: &WhaleId) -> bool {
        author.0 == "local" || self.profile.as_ref().is_some_and(|p| p.whale_id == *author)
    }

    fn resolve_peer_author(&self, author: &WhaleId) -> (String, u32) {
        if let Some(ev) = self.presence.iter().find(|p| p.profile.whale_id == *author) {
            let col = parse_hex_color(&ev.profile.accent_color)
                .unwrap_or_else(|| peer_accent_from_id(author));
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
        let theme = self.theme();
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
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(theme.text_faint))
                    .child(format_message_timestamp(timestamp)),
            )
            .child(
                div()
                    .id(SharedString::from(format!("msg-copy-{idx}")))
                    .size(px(22.0))
                    .rounded_md()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.copy_message_content(idx, copy_text.clone(), cx);
                        }),
                    )
                    .child(icon(
                        if just_copied { Icon::Check } else { Icon::Copy },
                        12.0,
                        if just_copied {
                            theme.success
                        } else {
                            theme.text_muted
                        },
                    )),
            )
    }

    fn wrap_hover_meta(
        &self,
        idx: usize,
        content: &str,
        timestamp: DateTime<Utc>,
        align_right: bool,
        body: gpui::AnyElement,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id(SharedString::from(format!("msg-hover-{idx}")))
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

    /// Renders user message text with any `@session:<id>` tokens replaced inline by
    /// `[DE] Session Title` (matching the inline composer appearance) and clickable to jump.
    fn render_user_message_text(
        &self,
        id: SharedString,
        content: &str,
        select_ctx: &TextSelectContext,
    ) -> crate::selectable_text::SelectableText {
        let spans = find_session_ref_spans(content);
        if spans.is_empty() {
            return select_ctx.wrap_plain(id, content.to_string());
        }
        let theme = self.theme();
        let mention_fg = if theme.is_dark { 0x1fa89e } else { 0x0f766e };
        let mut out = String::with_capacity(content.len() + spans.len() * 24);
        let mut highlights = Vec::new();
        let mut links = Vec::new();
        let mut pos = 0usize;

        for (span, token) in spans {
            if span.start > pos {
                out.push_str(&content[pos..span.start]);
            }
            let matched = self.threads.iter().find(|t| {
                let id_str = t.id.0.to_string().to_ascii_lowercase();
                id_str == token || id_str.starts_with(&token)
            });
            let (target, title, badge_text, badge_bg, badge_fg) = if let Some(t) = matched {
                let proj_opt = self.project_label_for_worktree(t.effective_project_root());
                let (bg, fg) = project_badge_palette(proj_opt.as_deref());
                (
                    format!("session:{}", t.id.0),
                    t.title.clone(),
                    project_monogram(proj_opt.as_deref()),
                    bg,
                    fg,
                )
            } else {
                let short: String = token.chars().take(8).collect();
                let (bg, fg) = project_badge_palette(None);
                (
                    String::new(),
                    format!("Session {short}"),
                    "SS".into(),
                    bg,
                    fg,
                )
            };

            let start = out.len();
            out.push_str(INLINE_BADGE_SPACER);
            let label_start = out.len();
            out.push_str(&title);
            let end = out.len();
            highlights.push((
                label_start..end,
                HighlightStyle {
                    color: Some(rgb(mention_fg).into()),
                    ..Default::default()
                },
            ));
            links.push(LinkSpan {
                byte_range: start..end,
                target,
                icon: None,
                badge: Some(InlineBadge {
                    text: badge_text,
                    bg: badge_bg,
                    fg: badge_fg,
                }),
            });
            pos = span.end;
        }
        if pos < content.len() {
            out.push_str(&content[pos..]);
        }

        let plain = SharedString::from(out);
        let styled = StyledText::new(plain.clone()).with_highlights(highlights);
        select_ctx.wrap_styled_with_links(id, styled, plain, links)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_user_bubble(
        &self,
        idx: usize,
        author: &WhaleId,
        content: &str,
        images: &[ImageAttachment],
        files: &[FileAttachment],
        timestamp: DateTime<Utc>,
        select_ctx: &TextSelectContext,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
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
                            .bg(rgb(theme.code_bg))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.lightbox_image = Some((pz.clone(), lz.clone()));
                                    cx.notify();
                                }),
                            )
                            .child(img(preview).size_full().object_fit(ObjectFit::Cover)),
                    );
                } else {
                    img_row = img_row.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(theme.surface_raised))
                            .border_1()
                            .border_color(rgb(theme.border_strong))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child(icon(Icon::Image, 12.5, theme.accent))
                            .child(
                                att.filename
                                    .clone()
                                    .unwrap_or_else(|| att.media_type.clone()),
                            ),
                    );
                }
            }
            inner = inner.child(img_row);
        }
        if !files.is_empty() {
            let mut file_row = div().flex().flex_row().flex_wrap().gap_1p5();
            for att in files {
                let meta = if att.size_bytes > 0 {
                    format!(" · {}", format_file_size(att.size_bytes))
                } else {
                    String::new()
                };
                file_row = file_row.child(
                    div()
                        .max_w(px(260.0))
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(theme.surface_raised))
                        .border_1()
                        .border_color(rgb(theme.border_strong))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .text_color(rgb(theme.text))
                        .child(icon(Icon::FileText, 12.5, theme.accent))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(format!("{}{meta}", att.filename)),
                        ),
                );
            }
            inner = inner.child(file_row);
        }
        if !content.is_empty() {
            inner = inner.child(self.render_user_message_text(
                SharedString::from(format!("user-msg-{idx}")),
                content,
                select_ctx,
            ));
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
                        .bg(rgb(theme.accent_surface))
                        .border_1()
                        .border_color(rgb(theme.border_strong))
                        .text_sm()
                        .text_color(rgb(theme.text))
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
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.text_muted))
                                .child(name),
                        ),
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
                        .bg(rgb(theme.surface))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .text_sm()
                        .text_color(rgb(theme.text_secondary))
                        .child(inner),
                )
                .into_any_element()
        };

        self.wrap_hover_meta(idx, content, timestamp, is_local, bubble, cx)
    }

    fn render_event(
        &self,
        idx: usize,
        ev: &ThreadEvent,
        select_ctx: &TextSelectContext,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = self.theme();
        let standard = self.message_style == MessageStyle::Standard;
        match ev {
            ThreadEvent::UserMessage {
                author,
                content,
                images,
                files,
                timestamp,
                ..
            } => self.render_user_bubble(
                idx, author, content, images, files, *timestamp, select_ctx, cx,
            ),
            ThreadEvent::AssistantMessage {
                content,
                reasoning_summary,
                timestamp,
                ..
            } => {
                let expanded = self.is_item_expanded(idx);
                let reasoning_el = reasoning_summary
                    .as_ref()
                    .filter(|r| !r.trim().is_empty())
                    .map(|reasoning| {
                        let headline = extract_thinking_headline(reasoning, 110);
                        if standard {
                            div()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(rgb(theme.accent_surface))
                                .border_1()
                                .border_color(rgb(theme.border_strong))
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("std-reason-{idx}")))
                                        .cursor_pointer()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_reasoning_expanded(idx, cx);
                                            }),
                                        )
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.accent))
                                        .child(icon(
                                            if expanded {
                                                Icon::ChevronDown
                                            } else {
                                                Icon::ChevronRight
                                            },
                                            12.0,
                                            theme.accent,
                                        ))
                                        .child(icon(Icon::Brain, 12.0, theme.accent))
                                        .child("Thought process")
                                        .when(!expanded, |el| {
                                            el.when_some(headline.clone(), |e, h| {
                                                e.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .font_weight(FontWeight::NORMAL)
                                                        .text_color(rgb(theme.text_muted))
                                                        .child(format!("· {h}")),
                                                )
                                            })
                                        }),
                                )
                                .when(expanded, |el| {
                                    el.child(self.render_reasoning_markdown_body(
                                        &format!("std-reason-{idx}"),
                                        format!("full-std-reason:{idx}"),
                                        reasoning,
                                        select_ctx,
                                        cx,
                                    ))
                                })
                                .into_any_element()
                        } else {
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("subtle-reason-{idx}")))
                                        .w_full()
                                        .min_w_0()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .hover(move |s| {
                                            s.bg(rgb(theme.row_hover)).text_color(rgb(theme.text))
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_reasoning_expanded(idx, cx);
                                            }),
                                        )
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .text_xs()
                                        .whitespace_nowrap()
                                        .text_color(if expanded {
                                            rgb(theme.text_secondary)
                                        } else {
                                            rgb(theme.text_faint)
                                        })
                                        .child(icon(
                                            if expanded {
                                                Icon::ChevronDown
                                            } else {
                                                Icon::ChevronRight
                                            },
                                            12.0,
                                            theme.text_faint,
                                        ))
                                        .child(icon(
                                            Icon::Brain,
                                            12.0,
                                            if expanded {
                                                theme.accent
                                            } else {
                                                theme.text_faint
                                            },
                                        ))
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .whitespace_nowrap()
                                                .child("Thought process"),
                                        )
                                        .when(!expanded, |el| {
                                            el.when_some(headline, |e, h| {
                                                e.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .whitespace_nowrap()
                                                        .text_color(rgb(theme.text_muted))
                                                        .child(format!("· {h}")),
                                                )
                                            })
                                        }),
                                )
                                .when(expanded, |el| {
                                    el.child(self.render_reasoning_markdown_body(
                                        &format!("reason-{idx}"),
                                        format!("full-reason:{idx}"),
                                        reasoning,
                                        select_ctx,
                                        cx,
                                    ))
                                })
                                .into_any_element()
                        }
                    });

                let text_el = render_markdown(
                    &format!("asst-md-{idx}"),
                    content,
                    theme,
                    self.appearance.code_font(),
                    self.appearance.config.code_font_size as f32,
                    select_ctx,
                    cx,
                );
                let body = if standard {
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .p_4()
                        .rounded_xl()
                        .bg(rgb(theme.surface))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.text_muted))
                                .child("Assistant"),
                        )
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
                self.wrap_hover_meta(idx, content, *timestamp, false, body, cx)
            }
            ThreadEvent::ToolInvoked { .. } | ThreadEvent::SubagentUpdated { .. } => {
                div().into_any_element()
            }
            ThreadEvent::ToolCompleted { result, .. } => div()
                .w_full()
                .min_w_0()
                .px_1()
                .text_xs()
                .text_color(if result.is_error {
                    rgb(theme.error)
                } else {
                    rgb(theme.text_faint)
                })
                .child(format!(
                    "{} {}",
                    result.name,
                    if result.is_error {
                        "failed"
                    } else {
                        "completed"
                    }
                ))
                .into_any_element(),
            ThreadEvent::Compacted {
                summary,
                compacted_events,
                estimated_tokens_before,
                estimated_tokens_after,
                ..
            } => {
                let expanded = self.expanded_items.contains(&idx);
                let label = if *estimated_tokens_before > 0 && *estimated_tokens_after > 0 {
                    format!(
                        "Context compacted · {compacted_events} events · {} → {} tok",
                        format_compact_tokens(*estimated_tokens_before),
                        format_compact_tokens(*estimated_tokens_after)
                    )
                } else {
                    format!("Context compacted · {compacted_events} events")
                };
                div()
                    .w_full()
                    .min_w_0()
                    .py_1()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id(SharedString::from(format!("compacted-toggle-{idx}")))
                            .w_full()
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2p5()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_item_expanded(idx, cx);
                                }),
                            )
                            .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle)))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.0))
                                    .text_color(rgb(theme.text_faint))
                                    .child(label),
                            )
                            .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle))),
                    )
                    .when(expanded, |el| {
                        el.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(rgb(theme.surface))
                                .border_1()
                                .border_color(rgb(theme.border_subtle))
                                .child(render_markdown(
                                    &format!("compacted-{idx}"),
                                    summary,
                                    theme,
                                    self.appearance.code_font(),
                                    self.appearance.config.code_font_size as f32,
                                    select_ctx,
                                    cx,
                                )),
                        )
                    })
                    .into_any_element()
            }
            ThreadEvent::ContextHandoff {
                strategy,
                from_provider,
                from_model,
                to_provider,
                to_model,
                reason,
                selected_items,
                omitted_items,
                covered_from_turn,
                covered_to_turn,
                delivery_status,
                summary,
                ..
            } => {
                let expanded = self.expanded_items.contains(&idx);
                let is_danger = matches!(
                    delivery_status,
                    dive_proto::ContextHandoffDeliveryStatus::Failed
                ) || matches!(strategy, dive_proto::ContextHandoffStrategy::RecoveryFallback);
                let has_details = !summary.trim().is_empty() || *selected_items > 0;
                let pill = self.render_t3_handoff_pill(
                    *strategy,
                    from_provider.as_deref(),
                    from_model.as_deref(),
                    to_provider,
                    to_model.as_deref(),
                    reason.as_deref(),
                    false,
                    is_danger,
                );
                div()
                    .w_full()
                    .min_w_0()
                    .py_1p5()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id(SharedString::from(format!("handoff-toggle-{idx}")))
                            .w_full()
                            .when(has_details, |el| el.cursor_pointer())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .when(has_details, |el| {
                                el.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_item_expanded(idx, cx);
                                    }),
                                )
                            })
                            .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle)))
                            .child(
                                div()
                                    .px_2p5()
                                    .py_0p5()
                                    .rounded_full()
                                    .when(has_details, |el| {
                                        el.hover(move |s| s.bg(rgb(theme.row_hover)))
                                    })
                                    .child(pill),
                            )
                            .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle))),
                    )
                    .when(expanded && has_details, |el| {
                        let meta_line = {
                            let mut parts = vec![strategy.label().to_string()];
                            if *covered_to_turn > 0 {
                                if *covered_from_turn == *covered_to_turn {
                                    parts.push(format!("Turn {covered_to_turn}"));
                                } else {
                                    parts.push(format!(
                                        "Turns {covered_from_turn}–{covered_to_turn}"
                                    ));
                                }
                            }
                            if *selected_items > 0 {
                                if *omitted_items > 0 {
                                    parts.push(format!(
                                        "{selected_items} items carried · {omitted_items} omitted"
                                    ));
                                } else {
                                    parts.push(format!("{selected_items} items carried"));
                                }
                            }
                            parts.join(" · ")
                        };
                        el.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .px_3()
                                .py_2p5()
                                .rounded_xl()
                                .bg(rgb(theme.surface))
                                .border_1()
                                .border_color(rgb(theme.border_subtle))
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(if is_danger {
                                            theme.error
                                        } else {
                                            theme.text_secondary
                                        }))
                                        .child(meta_line),
                                )
                                .when(!summary.trim().is_empty(), |el2| {
                                    el2.child(render_markdown(
                                        &format!("handoff-{idx}"),
                                        summary,
                                        theme,
                                        self.appearance.code_font(),
                                        self.appearance.config.code_font_size as f32,
                                        select_ctx,
                                        cx,
                                    ))
                                }),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    fn provider_display_name(&self, provider_id: &str) -> String {
        self.runtime_settings
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| provider_id.to_string())
    }

    fn provider_accent_color(&self, provider_id: &str) -> u32 {
        let p = self
            .runtime_settings
            .providers
            .iter()
            .find(|p| p.id == provider_id);
        provider_brand_color(p)
    }

    fn format_handoff_endpoint(
        &self,
        provider_id: &str,
        model: Option<&str>,
        include_provider: bool,
    ) -> String {
        let model_trimmed = model.map(str::trim).filter(|s| !s.is_empty());
        let pname = self.provider_display_name(provider_id);
        match (include_provider, model_trimmed) {
            (false, Some(m)) => m.to_string(),
            (true, Some(m)) if !pname.eq_ignore_ascii_case(m) => format!("{pname} · {m}"),
            (_, Some(m)) => m.to_string(),
            (_, None) => pname,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_t3_handoff_pill(
        &self,
        strategy: dive_proto::ContextHandoffStrategy,
        from_provider: Option<&str>,
        from_model: Option<&str>,
        to_provider: &str,
        to_model: Option<&str>,
        reason: Option<&str>,
        pending: bool,
        is_danger: bool,
    ) -> gpui::Div {
        let theme = self.theme();
        let base_color = if is_danger {
            theme.error
        } else {
            theme.text_muted
        };

        if matches!(strategy, dive_proto::ContextHandoffStrategy::FreshContext) {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(px(11.0))
                .text_color(rgb(theme.text_muted))
                .child(icon(Icon::Sparkles, 11.5, theme.text_muted))
                .child(div().font_weight(FontWeight::MEDIUM).child("New session"));
        }
        if matches!(strategy, dive_proto::ContextHandoffStrategy::ForkContext) {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(px(11.0))
                .text_color(rgb(theme.text_muted))
                .child(icon(Icon::GitBranch, 11.5, theme.text_muted))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Forked from conversation"),
                );
        }
        if matches!(
            strategy,
            dive_proto::ContextHandoffStrategy::WorktreeHandoff
        ) {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(px(11.0))
                .text_color(rgb(theme.text_muted))
                .child(icon(Icon::GitBranch, 11.5, theme.text_muted))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Worktree handoff"),
                );
        }

        if reason == Some("model_switch") {
            let from_lbl = from_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| from_provider.unwrap_or("previous"));
            let to_lbl = to_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(to_provider);
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(px(11.0))
                .text_color(rgb(theme.text_muted))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(from_lbl.to_string()),
                )
                .child(icon(Icon::ArrowRight, 11.0, theme.text_faint))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(to_lbl.to_string()),
                );
        }

        let label: &'static str = if pending {
            "Context handoff pending"
        } else {
            match strategy {
                dive_proto::ContextHandoffStrategy::RecoveryFallback => {
                    "Context handoff · Recovery"
                }
                dive_proto::ContextHandoffStrategy::ForkDelta => "Merged from fork",
                dive_proto::ContextHandoffStrategy::ImportedContext => "Imported context",
                _ => "Context handoff",
            }
        };
        let lead_icon = if is_danger {
            Icon::AlertTriangle
        } else {
            Icon::ArrowLeftRight
        };
        let same_provider = from_provider.is_none_or(|f| f == to_provider);
        let include_provider = !same_provider;

        let from_chip = from_provider.map(|fp| {
            let lbl = self.format_handoff_endpoint(fp, from_model, include_provider);
            let col = if is_danger {
                theme.error
            } else {
                self.provider_accent_color(fp)
            };
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(div().size(px(5.5)).rounded_full().bg(rgb(col)))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(if is_danger {
                            theme.error
                        } else {
                            theme.text_secondary
                        }))
                        .child(lbl),
                )
        });
        let to_lbl = self.format_handoff_endpoint(to_provider, to_model, include_provider);
        let to_col = if is_danger {
            theme.error
        } else {
            self.provider_accent_color(to_provider)
        };
        let to_chip = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .child(div().size(px(5.5)).rounded_full().bg(rgb(to_col)))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(if is_danger {
                        theme.error
                    } else {
                        theme.text_secondary
                    }))
                    .child(to_lbl),
            );

        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap_2()
            .text_size(px(11.0))
            .text_color(rgb(base_color))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(icon(lead_icon, 11.5, base_color))
                    .child(div().font_weight(FontWeight::MEDIUM).child(label)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .when_some(from_chip, |el, chip| {
                        el.child(chip)
                            .child(icon(Icon::ArrowRight, 11.0, theme.text_faint))
                    })
                    .child(to_chip),
            )
    }

    fn render_live_handoff_notice(&self, notice: &dive_proto::ContextHandoffNotice) -> gpui::Div {
        let theme = self.theme();
        let is_danger = matches!(
            notice.strategy,
            dive_proto::ContextHandoffStrategy::RecoveryFallback
        );
        let pill = self.render_t3_handoff_pill(
            notice.strategy,
            notice.from_provider.as_deref(),
            notice.from_model.as_deref(),
            &notice.to_provider,
            notice.to_model.as_deref(),
            notice.reason.as_deref(),
            false,
            is_danger,
        );
        div()
            .w_full()
            .min_w_0()
            .py_1p5()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle)))
            .child(div().px_2p5().py_0p5().rounded_full().child(pill))
            .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle)))
    }

    /// T3-style live `Context handoff pending` divider rendered at the bottom of the timeline
    /// before the user sends their next message whenever switching provider or model family.
    fn render_pending_handoff_divider(&self) -> Option<gpui::Div> {
        let tid = self.active_thread?;
        let after_fresh = match self.events.iter().rposition(|ev| {
            matches!(
                ev,
                ThreadEvent::ContextHandoff {
                    strategy: dive_proto::ContextHandoffStrategy::FreshContext,
                    ..
                }
            )
        }) {
            Some(i) => &self.events[i + 1..],
            None => &self.events[..],
        };
        let has_prior_turn = after_fresh.iter().any(|e| {
            matches!(
                e,
                ThreadEvent::UserMessage { .. } | ThreadEvent::AssistantMessage { .. }
            )
        });
        if !has_prior_turn {
            return None;
        }

        let thread_meta = self.threads.iter().find(|t| t.id == tid);
        let (last_pid, last_model): (String, Option<String>) = if let Some(pid) =
            thread_meta.and_then(|t| t.last_provider_id.clone())
        {
            (pid, thread_meta.and_then(|t| t.last_model.clone()))
        } else {
            after_fresh.iter().rev().find_map(|ev| match ev {
                ThreadEvent::ContextHandoff {
                    to_provider,
                    to_model,
                    ..
                } if to_provider != "worktree" && to_provider != "local" => {
                    Some((to_provider.clone(), to_model.clone()))
                }
                _ => None,
            })?
        };

        let target_pid = self.runtime_settings.active_provider_id.as_str();
        let target_model = self.runtime_settings.active_model.as_str();
        let protocol_changed = last_pid == target_pid
            && last_model
                .as_deref()
                .zip(
                    self.runtime_settings
                        .providers
                        .iter()
                        .find(|p| p.id == target_pid),
                )
                .is_some_and(|(lm, prov)| {
                    prov.protocol_for_model(lm) != prov.protocol_for_model(target_model)
                });
        let needs_handoff = dive_proto::requires_context_handoff(
            &last_pid,
            last_model.as_deref(),
            target_pid,
            Some(target_model),
        ) || protocol_changed;
        let same_family_switch = dive_proto::is_same_family_model_switch(
            &last_pid,
            last_model.as_deref(),
            target_pid,
            Some(target_model),
        ) && !protocol_changed;
        if !needs_handoff && !same_family_switch {
            return None;
        }

        let theme = self.theme();
        let pill = self.render_t3_handoff_pill(
            dive_proto::ContextHandoffStrategy::FullThread,
            Some(&last_pid),
            last_model.as_deref(),
            target_pid,
            Some(target_model),
            if same_family_switch {
                Some("model_switch")
            } else {
                Some("pending")
            },
            needs_handoff,
            false,
        );
        Some(
            div()
                .w_full()
                .min_w_0()
                .py_1p5()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle)))
                .child(div().px_2p5().py_0p5().rounded_full().child(pill))
                .child(div().flex_1().h(px(1.0)).bg(rgb(theme.border_subtle))),
        )
    }
}

/// When the active thread has a live stream, any persisted `ToolInvoked` / `ToolCompleted` events
/// after the latest `UserMessage` (with no subsequent `AssistantMessage`) are already rendered in
/// `render_streaming_block`. Skip them from the historical feed so a duplicate collapsed tool
/// group never appears above the live `Working for ...` header.
fn compute_active_turn_skip_from(
    events: &[ThreadEvent],
    is_streaming_active_thread: bool,
) -> Option<usize> {
    if !is_streaming_active_thread {
        return None;
    }
    let last_user_idx = events
        .iter()
        .rposition(|e| matches!(e, ThreadEvent::UserMessage { .. }))?;
    let has_assistant_after = events[last_user_idx + 1..]
        .iter()
        .any(|e| matches!(e, ThreadEvent::AssistantMessage { .. }));
    (!has_assistant_after).then_some(last_user_idx + 1)
}

/// Computes cumulative work duration (in seconds) across all turns in a session so the topbar
/// can display total elapsed work time persistently above the conversation feed.
#[cfg(test)]
fn compute_total_work_secs(events: &[ThreadEvent], active_stream_elapsed: Option<f32>) -> f32 {
    let skip_from = compute_active_turn_skip_from(events, active_stream_elapsed.is_some());
    let mut total_secs = 0.0f32;
    let mut turn_start: Option<DateTime<Utc>> = None;
    let mut turn_last_work: Option<DateTime<Utc>> = None;

    let flush_turn =
        |start: &mut Option<DateTime<Utc>>, last: &mut Option<DateTime<Utc>>, acc: &mut f32| {
            if let (Some(s), Some(e)) = (start.take(), last.take()) {
                *acc += (e - s).num_milliseconds().max(0) as f32 / 1000.0;
            } else {
                *start = None;
                *last = None;
            }
        };

    for (idx, ev) in events.iter().enumerate() {
        if let Some(sf) = skip_from
            && idx >= sf
        {
            break;
        }
        match ev {
            ThreadEvent::UserMessage { timestamp, .. } => {
                flush_turn(&mut turn_start, &mut turn_last_work, &mut total_secs);
                turn_start = Some(*timestamp);
            }
            ThreadEvent::ToolInvoked { timestamp, .. }
            | ThreadEvent::ToolCompleted { timestamp, .. } => {
                if turn_start.is_none() {
                    turn_start = Some(*timestamp);
                }
                turn_last_work = Some(*timestamp);
            }
            ThreadEvent::AssistantMessage { timestamp, .. } => {
                if turn_start.is_some() {
                    turn_last_work = Some(*timestamp);
                    flush_turn(&mut turn_start, &mut turn_last_work, &mut total_secs);
                }
            }
            ThreadEvent::Compacted { .. }
            | ThreadEvent::SubagentUpdated { .. }
            | ThreadEvent::ContextHandoff { .. } => {}
        }
    }
    flush_turn(&mut turn_start, &mut turn_last_work, &mut total_secs);
    total_secs + active_stream_elapsed.unwrap_or(0.0).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::{
        clip_text_head, clip_text_head_tail, compute_active_turn_skip_from, compute_total_work_secs,
    };
    use chrono::{Duration, Utc};
    use dive_proto::{ThreadEvent, ThreadId, ToolCall, ToolResult, TurnId, WhaleId};

    #[test]
    fn inline_preview_clipping_keeps_head_and_tail_without_nested_scroll() {
        let short = "a\nb\nc";
        assert_eq!(clip_text_head(short, 10), ("a\nb\nc".into(), 3, 0));
        assert_eq!(clip_text_head_tail(short, 4, 4), ("a\nb\nc".into(), 3, 0));

        let long = (1..=40)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (preview, total, hidden) = clip_text_head_tail(&long, 5, 4);
        assert_eq!(total, 40);
        assert_eq!(hidden, 31);
        assert!(preview.contains("line-1"));
        assert!(preview.contains("line-5"));
        assert!(preview.contains("31 lines omitted"));
        assert!(preview.contains("line-40"));
    }

    #[test]
    fn skips_in_flight_persisted_tools_and_sums_total_work_secs() {
        let tid = ThreadId::new();
        let t1 = TurnId::new();
        let t2 = TurnId::new();
        let t0 = Utc::now();
        let events = vec![
            // Finished turn 1: 45s total
            ThreadEvent::UserMessage {
                thread_id: tid,
                turn_id: t1,
                author: WhaleId("u".into()),
                content: "first".into(),
                images: vec![],
                files: vec![],
                timestamp: t0,
            },
            ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: t1,
                call: ToolCall {
                    id: "c1".into(),
                    name: "run_command".into(),
                    arguments_json: "{}".into(),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: t0 + Duration::seconds(10),
            },
            ThreadEvent::ToolCompleted {
                thread_id: tid,
                turn_id: t1,
                result: ToolResult {
                    tool_call_id: "c1".into(),
                    name: "run_command".into(),
                    output: "ok".into(),
                    is_error: false,
                    duration_ms: None,
                },
                timestamp: t0 + Duration::seconds(30),
            },
            ThreadEvent::AssistantMessage {
                thread_id: tid,
                turn_id: t1,
                content: "done".into(),
                reasoning_summary: None,
                usage: None,
                timestamp: t0 + Duration::seconds(45),
            },
            // Active streaming turn 2 (with 1 already-persisted tool call)
            ThreadEvent::UserMessage {
                thread_id: tid,
                turn_id: t2,
                author: WhaleId("u".into()),
                content: "second".into(),
                images: vec![],
                files: vec![],
                timestamp: t0 + Duration::seconds(60),
            },
            ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: t2,
                call: ToolCall {
                    id: "c2".into(),
                    name: "run_command".into(),
                    arguments_json: "{}".into(),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: t0 + Duration::seconds(65),
            },
        ];

        assert_eq!(compute_active_turn_skip_from(&events, true), Some(5));
        assert_eq!(compute_active_turn_skip_from(&events, false), None);

        // Finished turn 1 (45s) + active stream (137s) = 182s (no double-counting c2).
        let total = compute_total_work_secs(&events, Some(137.0));
        assert!((total - 182.0).abs() < 0.01, "total={total}");

        // Without active stream: turn 1 (45s) + persisted turn 2 work (5s) = 50s.
        let idle_total = compute_total_work_secs(&events, None);
        assert!((idle_total - 50.0).abs() < 0.01, "idle_total={idle_total}");
    }

    #[test]
    fn projects_latest_tasks_and_merges_live_subagent_activities() {
        use crate::app::helpers::{
            LiveToolEntry, extract_session_subagents, extract_session_tasks,
        };
        use dive_proto::{SubagentActivity, SubagentRunStatus};

        let tid = ThreadId::new();
        let turn = TurnId::new();
        let now = Utc::now();
        let child_a = ThreadId::new();
        let child_b = ThreadId::new();

        let events = vec![
            ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: turn,
                call: ToolCall {
                    id: "t1".into(),
                    name: "todo_write".into(),
                    arguments_json: r#"{"items":[{"content":"Step A","status":"completed"},{"content":"Step B","status":"in_progress"}]}"#.into(),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: now,
            },
            // Errored todo_write must be ignored.
            ThreadEvent::ToolInvoked {
                thread_id: tid,
                turn_id: turn,
                call: ToolCall {
                    id: "t2".into(),
                    name: "todo_write".into(),
                    arguments_json: r#"{"items":[{"content":"Bad","status":"pending"}]}"#.into(),
                },
                brief: None,
                reasoning_content: None,
                reasoning_signature: None,
                usage: None,
                timestamp: now,
            },
            ThreadEvent::ToolCompleted {
                thread_id: tid,
                turn_id: turn,
                result: ToolResult {
                    tool_call_id: "t2".into(),
                    name: "todo_write".into(),
                    output: "invalid".into(),
                    is_error: true,
                    duration_ms: None,
                },
                timestamp: now,
            },
            ThreadEvent::SubagentUpdated {
                thread_id: tid,
                activity: SubagentActivity {
                    subagent_id: "sub-1".into(),
                    child_thread_id: child_a,
                    task: "Inspect routes".into(),
                    mode: "read_only".into(),
                    background: true,
                    status: SubagentRunStatus::Running,
                    steps: 1,
                    completion_tokens: 120,
                    elapsed_ms: 1500,
                    last_activity: Some("read_file: routes.rs".into()),
                    error: None,
                },
                timestamp: now,
            },
        ];

        // Persisted projection picks t1 and ignores errored t2.
        let persisted_tasks = extract_session_tasks(&events, None);
        assert_eq!(persisted_tasks.len(), 2);
        assert_eq!(persisted_tasks[0].content, "Step A");
        assert_eq!(persisted_tasks[1].status, "in_progress");

        // Live overlay supersedes persisted tasks cleanly (supports incremental `updates`).
        let live_tools = vec![LiveToolEntry {
            call: ToolCall {
                id: "t3".into(),
                name: "todo_write".into(),
                arguments_json: r#"{"updates":[{"id":"2","status":"completed"}]}"#.into(),
            },
            result: None,
        }];
        let live_tasks = extract_session_tasks(&events, Some(&live_tools));
        assert_eq!(live_tasks.len(), 2);
        assert_eq!(live_tasks[0].content, "Step A");
        assert_eq!(live_tasks[1].content, "Step B");
        assert!(live_tasks.iter().all(|t| t.status == "completed"));

        // Live subagent updates overwrite matching IDs in place while preserving order.
        let live_subs = vec![
            SubagentActivity {
                subagent_id: "sub-1".into(),
                child_thread_id: child_a,
                task: "Inspect routes".into(),
                mode: "read_only".into(),
                background: true,
                status: SubagentRunStatus::Completed,
                steps: 3,
                completion_tokens: 640,
                elapsed_ms: 4200,
                last_activity: None,
                error: None,
            },
            SubagentActivity {
                subagent_id: "sub-2".into(),
                child_thread_id: child_b,
                task: "Run test suite".into(),
                mode: "workspace".into(),
                background: true,
                status: SubagentRunStatus::Running,
                steps: 2,
                completion_tokens: 300,
                elapsed_ms: 2100,
                last_activity: Some("run_command: cargo test".into()),
                error: None,
            },
        ];
        let merged = extract_session_subagents(&events, Some(&live_subs));
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].subagent_id, "sub-1");
        assert_eq!(merged[0].status, SubagentRunStatus::Completed);
        assert_eq!(merged[0].steps, 3);
        assert_eq!(merged[1].subagent_id, "sub-2");
    }

    #[test]
    fn worktree_thread_groups_under_project_root_and_matches_branch_search() {
        use super::super::helpers::thread_matches_search_query;
        use dive_proto::{ProjectEntry, ThreadId, ThreadSummary};

        let now = Utc::now();
        let projects = vec![ProjectEntry {
            id: "dive".into(),
            name: "dive".into(),
            path: "/Users/dev/dive".into(),
        }];
        let wt_thread = ThreadSummary {
            id: ThreadId::new(),
            title: "Implement worktree support".into(),
            worktree: Some("/Users/dev/.dive/worktrees/dive/feat-wt".into()),
            project_root: Some("/Users/dev/dive".into()),
            worktree_branch: Some("feat/worktree-ux".into()),
            managed_worktree: true,
            shared_in_ocean: false,
            pinned: false,
            archived: false,
            parent_thread_id: None,
            snoozed_until: None,
            last_provider_id: None,
            last_model: None,
            created_at: now,
            updated_at: now,
        };
        assert_eq!(wt_thread.effective_project_root(), Some("/Users/dev/dive"));
        assert!(wt_thread.is_isolated_worktree());
        assert!(thread_matches_search_query(
            &wt_thread,
            &projects,
            "worktree-ux"
        ));
        assert!(thread_matches_search_query(&wt_thread, &projects, "dive"));

        let local_thread = ThreadSummary {
            id: ThreadId::new(),
            title: "Main checkout session".into(),
            worktree: Some("/Users/dev/dive".into()),
            project_root: None,
            worktree_branch: None,
            managed_worktree: false,
            shared_in_ocean: false,
            pinned: false,
            archived: false,
            parent_thread_id: None,
            snoozed_until: None,
            last_provider_id: None,
            last_model: None,
            created_at: now,
            updated_at: now,
        };
        assert_eq!(
            local_thread.effective_project_root(),
            Some("/Users/dev/dive")
        );
        assert!(!local_thread.is_isolated_worktree());
    }
}

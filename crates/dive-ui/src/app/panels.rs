use super::helpers::*;
use super::ui_kit::{divider, icon_btn_hover};
use super::*;
use crate::browser::{SideBrowser, normalize_browser_url};
use crate::icons::{Icon, icon, icon_rotated};
use crate::keybindings::{KeybindingAction, format_keystroke_display};
use crate::markdown::normalize_url_key;
use crate::selectable_text::open_link_target_external;
use crate::terminal::TerminalView;
use dive_proto::ThreadEvent;
use gpui::{
    ClipboardItem, Context, CursorStyle, Focusable, FontWeight, Modifiers, MouseButton,
    MouseDownEvent, SharedString, Window, div, prelude::*, px, rgb, rgba,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

impl DiveApp {
    pub(super) fn active_terminal_is_focused(&self, w: &Window, cx: &App) -> bool {
        self.terminal_open
            && self
                .terminals
                .get(self.active_terminal_idx)
                .is_some_and(|t| t.read(cx).focus_handle(cx).is_focused(w))
    }

    pub(super) fn sync_terminals_appearance(&mut self, cx: &mut Context<Self>) {
        let palette = self.theme();
        let font = SharedString::from(self.appearance.terminal_font().to_string());
        let size = self.appearance.config.terminal_font_size as f32;
        for term in &self.terminals {
            term.update(cx, |t, cx| {
                t.set_appearance(palette, font.clone(), size, cx)
            });
        }
    }

    pub(super) fn open_new_terminal_tab(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let cwd = self
            .effective_project_dir()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let palette = self.theme();
        let font = SharedString::from(self.appearance.terminal_font().to_string());
        let size = self.appearance.config.terminal_font_size as f32;
        let term = cx.new(|cx| TerminalView::new(cwd, palette, font, size, cx));
        self.terminals.push(term.clone());
        self.active_terminal_idx = self.terminals.len() - 1;
        w.focus(&term.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn close_terminal_tab(
        &mut self,
        idx: usize,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if idx >= self.terminals.len() {
            return;
        }
        self.terminals.remove(idx);
        if self.terminals.is_empty() {
            self.active_terminal_idx = 0;
            self.terminal_open = false;
            self.focus_prompt(w, cx);
        } else {
            self.active_terminal_idx = self.active_terminal_idx.min(self.terminals.len() - 1);
            if let Some(t) = self.terminals.get(self.active_terminal_idx) {
                w.focus(&t.focus_handle(cx), cx);
            }
        }
        cx.notify();
    }

    fn ensure_active_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.terminals.is_empty() {
            self.open_new_terminal_tab(w, cx);
        } else if let Some(t) = self.terminals.get(self.active_terminal_idx) {
            w.focus(&t.focus_handle(cx), cx);
        }
    }

    pub(super) fn toggle_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.terminal_open = !self.terminal_open;
        if self.terminal_open {
            self.ensure_active_terminal(w, cx);
        } else {
            self.focus_prompt(w, cx);
        }
        cx.notify();
    }

    pub(super) fn on_toggle_terminal(
        &mut self,
        _: &ToggleTerminal,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording_keybinding.is_none() {
            self.toggle_terminal(w, cx);
        }
    }

    pub(super) fn send_to_terminal(&mut self, input: &str, w: &mut Window, cx: &mut Context<Self>) {
        if !self.terminal_open {
            self.terminal_open = true;
        }
        self.ensure_active_terminal(w, cx);
        if let Some(term) = self.terminals.get(self.active_terminal_idx) {
            term.read(cx).write_bytes(input.as_bytes());
        }
        cx.notify();
    }

    pub(super) fn effective_side_panel_width(&self) -> f32 {
        let base = if let Some(custom) = self.side_panel_custom_width {
            custom
        } else if self.side_panel_tab == SidePanelTab::Browser {
            520.0
        } else {
            340.0
        };
        let max_w = (self.window_width_px - self.sidebar_width_px - 380.0).max(300.0);
        base.clamp(300.0, max_w)
    }

    pub(super) fn ensure_side_browser(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.side_browser.is_some() {
            return true;
        }
        match SideBrowser::new(window, cx) {
            Ok(browser) => {
                let theme = self.theme();
                browser.set_background(rgb(theme.canvas), cx);
                browser.reserve_action::<ToggleSidePanel>();
                browser.reserve_action::<ToggleSettings>();
                browser.reserve_action::<ToggleSidebar>();
                browser.reserve_action::<ToggleTerminal>();
                browser.reserve_action::<EscapeAction>();
                browser.reserve_action::<CloseWindow>();
                self.side_browser = Some(browser);
                self.browser_error = None;
                true
            }
            Err(err) => {
                self.browser_error = Some(err.to_string());
                false
            }
        }
    }

    pub(super) fn open_url_in_side_panel(
        &mut self,
        raw_url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(url) = normalize_browser_url(raw_url) else {
            return;
        };
        self.side_panel_open = true;
        self.side_panel_tab = SidePanelTab::Browser;
        self.side_panel_width_px = self.effective_side_panel_width();
        self.browser_requested_url = Some(url.clone());
        self.browser_last_synced_url = Some(url.clone());
        self.browser_url_input.update(cx, |input, cx| {
            input.set_text(url.clone(), window, cx);
        });
        if self.ensure_side_browser(window, cx) {
            if let Some(browser) = &self.side_browser {
                browser.navigate(&url);
                self.browser_state = browser.nav_state();
            }
            self.ensure_anim_loop(cx);
        } else {
            open_link_target_external(&url);
            self.show_toast(
                "Opened in default browser (embedded browser unavailable).",
                false,
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn navigate_side_browser(
        &mut self,
        raw_url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_url_in_side_panel(raw_url, window, cx);
    }

    pub(super) fn open_link_with_modifiers(
        &mut self,
        target: &str,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let modifier_held = modifiers.platform || modifiers.control;
            match self.appearance.resolve_link_target(modifier_held) {
                LinkOpenTarget::SidePanel => {
                    self.open_url_in_side_panel(trimmed, window, cx);
                }
                LinkOpenTarget::DefaultBrowser => {
                    open_link_target_external(trimmed);
                }
            }
        } else {
            open_link_target_external(trimmed);
        }
    }

    pub(super) fn sync_side_browser_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browser) = &self.side_browser else {
            return;
        };
        let state = browser.nav_state();
        if let Some(url) = state.url.clone() {
            if let Some(title) = state
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.url_title_cache
                    .insert(normalize_url_key(&url), title.to_string());
            }
            let url_changed = self.browser_last_synced_url.as_deref() != Some(url.as_str());
            let input_focused = self
                .browser_url_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window);
            if url_changed && !input_focused {
                self.browser_last_synced_url = Some(url.clone());
                self.browser_url_input.update(cx, |input, cx| {
                    input.set_text(url, window, cx);
                });
            }
        }
        self.browser_state = state;
    }

    pub(super) fn toggle_side_panel(&mut self, cx: &mut Context<Self>) {
        self.side_panel_open = !self.side_panel_open;
        if self.side_panel_open && self.side_panel_tab == SidePanelTab::Changes {
            self.refresh_git_changes(cx);
        }
        cx.notify();
    }

    pub(super) fn on_toggle_side_panel(
        &mut self,
        _: &ToggleSidePanel,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording_keybinding.is_none() {
            self.toggle_side_panel(cx);
        }
    }

    pub(super) fn refresh_git_changes(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.effective_project_dir() else {
            self.git_branch = None;
            self.git_changes.clear();
            self.selected_diff_file = None;
            self.selected_diff_text.clear();
            self.loading_git_changes = false;
            cx.notify();
            return;
        };
        self.loading_git_changes = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        let prev_selected = self.selected_diff_file.clone();
        cx.spawn(async move |this, cx| {
            let (branch, files) = cx
                .background_executor()
                .spawn(async move {
                    let git = |args: &[&str]| {
                        Command::new("git")
                            .args(args)
                            .current_dir(&root)
                            .output()
                            .ok()
                            .filter(|o| o.status.success())
                            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    };
                    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"])
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let status_out =
                        git(&["status", "--porcelain=v1", "-uall"]).unwrap_or_default();

                    let mut numstat: HashMap<String, (usize, usize)> = HashMap::new();
                    for args in [
                        &["diff", "--numstat"][..],
                        &["diff", "--cached", "--numstat"][..],
                    ] {
                        if let Some(out) = git(args) {
                            for line in out.lines() {
                                let parts: Vec<&str> = line.split('\t').collect();
                                if parts.len() >= 3 {
                                    let e = numstat.entry(parts[2].to_string()).or_default();
                                    e.0 += parts[0].parse::<usize>().unwrap_or(0);
                                    e.1 += parts[1].parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                    }

                    let files = status_out
                        .lines()
                        .filter(|l| l.len() >= 4)
                        .map(|line| {
                            let code = line[..2].trim();
                            let raw = line[3..].trim();
                            let path = raw
                                .rsplit(" -> ")
                                .next()
                                .unwrap_or(raw)
                                .trim_matches('"')
                                .to_string();
                            let (added, removed) = numstat.get(&path).copied().unwrap_or((0, 0));
                            GitChangedFile {
                                status: if code.is_empty() {
                                    "M".into()
                                } else {
                                    code.into()
                                },
                                path,
                                added,
                                removed,
                            }
                        })
                        .collect::<Vec<_>>();
                    (branch, files)
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                app.loading_git_changes = false;
                app.git_branch = branch;
                app.git_changes = files;
                let next = prev_selected
                    .filter(|p| app.git_changes.iter().any(|f| &f.path == p))
                    .or_else(|| app.git_changes.first().map(|f| f.path.clone()));
                if let Some(file) = next {
                    app.load_git_file_diff(file, cx);
                } else {
                    app.selected_diff_file = None;
                    app.selected_diff_text.clear();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn load_git_file_diff(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(root) = self.effective_project_dir() else {
            return;
        };
        let untracked = self
            .git_changes
            .iter()
            .any(|f| f.path == path && f.status == "??");
        self.selected_diff_file = Some(path.clone());
        self.loading_git_diff = true;
        self.ensure_anim_loop(cx);
        cx.notify();

        let target = path.clone();
        cx.spawn(async move |this, cx| {
            let diff = cx
                .background_executor()
                .spawn(async move {
                    if untracked {
                        match std::fs::read_to_string(root.join(&target)) {
                            Ok(content) => {
                                let mut out = format!("--- /dev/null\n+++ b/{target}\n");
                                for l in content.lines().take(240) {
                                    out.push('+');
                                    out.push_str(l);
                                    out.push('\n');
                                }
                                if content.lines().count() > 240 {
                                    out.push_str("... (truncated)\n");
                                }
                                out
                            }
                            Err(e) => format!("(binary or unreadable file: {e})"),
                        }
                    } else {
                        let run = |args: &[&str]| {
                            Command::new("git")
                                .args(args)
                                .current_dir(&root)
                                .output()
                                .ok()
                                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                                .filter(|s| !s.trim().is_empty())
                        };
                        run(&["diff", "--no-color", "--", &target])
                            .or_else(|| run(&["diff", "--cached", "--no-color", "--", &target]))
                            .unwrap_or_else(|| "(no textual diff)".into())
                    }
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                if app.selected_diff_file.as_deref() == Some(path.as_str()) {
                    app.selected_diff_text = diff;
                    app.loading_git_diff = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn render_bottom_terminal_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let shortcut =
            format_keystroke_display(self.keybindings.binding(KeybindingAction::ToggleTerminal));
        let active_term = self.terminals.get(self.active_terminal_idx).cloned();
        let cwd_label = active_term
            .as_ref()
            .map(|t| shorten_home_path(&t.read(cx).cwd().to_string_lossy()))
            .unwrap_or_default();
        let exited = active_term.as_ref().is_some_and(|t| t.read(cx).is_exited());

        let mut tabs = div().flex().flex_row().items_center().gap_1().min_w_0();
        for (idx, term) in self.terminals.iter().enumerate() {
            let sel = idx == self.active_terminal_idx;
            let label = format!("{} {}", term.read(cx).title(), idx + 1);
            let show_close = self.terminals.len() > 1;
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("term-tab-{idx}")))
                    .h(px(22.0))
                    .px_2()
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
                    .gap_1()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, w, cx| {
                            this.active_terminal_idx = idx;
                            if let Some(t) = this.terminals.get(idx) {
                                w.focus(&t.focus_handle(cx), cx);
                            }
                            cx.notify();
                        }),
                    )
                    .child(icon(
                        Icon::Terminal,
                        11.5,
                        if sel { theme.accent } else { theme.text_muted },
                    ))
                    .child(
                        div()
                            .text_size(px(11.0))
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
                            .child(label),
                    )
                    .when(show_close, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("term-tab-close-{idx}")))
                                .size(px(14.0))
                                .rounded_sm()
                                .hover(move |s| s.bg(rgb(theme.border_strong)))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, w, cx| {
                                        cx.stop_propagation();
                                        this.close_terminal_tab(idx, w, cx);
                                    }),
                                )
                                .child(icon(Icon::X, 9.5, theme.text_muted)),
                        )
                    }),
            );
        }

        div()
            .flex_shrink_0()
            .w_full()
            .h(px(self.terminal_height_px))
            .bg(rgb(theme.terminal_bg))
            .border_t_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(32.0))
                    .flex_shrink_0()
                    .px_2p5()
                    .bg(rgb(theme.surface))
                    .border_b_1()
                    .border_color(rgb(theme.border_subtle))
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
                            .min_w_0()
                            .gap_1p5()
                            .child(tabs)
                            .child(
                                icon_btn_hover("term-new-tab", 22.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            this.open_new_terminal_tab(w, cx)
                                        }),
                                    )
                                    .child(icon(Icon::Plus, 12.5, theme.text_muted)),
                            )
                            .when(!cwd_label.is_empty(), |el| {
                                el.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .pl_1()
                                        .text_size(px(11.0))
                                        .text_color(rgb(theme.text_faint))
                                        .child(cwd_label),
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
                            .child(
                                div()
                                    .id("term-restart-btn")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .text_size(px(10.5))
                                    .text_color(if exited {
                                        rgb(theme.accent)
                                    } else {
                                        rgb(theme.text_muted)
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            let dir = this.effective_project_dir();
                                            if let Some(t) = this
                                                .terminals
                                                .get(this.active_terminal_idx)
                                                .cloned()
                                            {
                                                t.update(cx, |term, cx| term.restart(dir, cx));
                                                w.focus(&t.focus_handle(cx), cx);
                                            }
                                        }),
                                    )
                                    .child("Restart"),
                            )
                            .child(
                                div()
                                    .id("term-clear-btn")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                                    .cursor_pointer()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.text_muted))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| {
                                            if let Some(t) = this
                                                .terminals
                                                .get(this.active_terminal_idx)
                                                .cloned()
                                            {
                                                t.update(cx, |term, cx| term.clear(cx));
                                                w.focus(&t.focus_handle(cx), cx);
                                            }
                                        }),
                                    )
                                    .child("Clear"),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(theme.surface_raised))
                                    .text_size(px(10.0))
                                    .text_color(rgb(theme.text_faint))
                                    .child(shortcut),
                            )
                            .child(
                                icon_btn_hover("term-close-btn", 22.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, w, cx| this.toggle_terminal(w, cx)),
                                    )
                                    .child(icon(Icon::X, 12.5, theme.text_muted)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .overflow_hidden()
                    .when_some(active_term, |el, term| el.child(term)),
            )
    }

    pub(super) fn render_right_side_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let active_tab = self.side_panel_tab;
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let shortcut =
            format_keystroke_display(self.keybindings.binding(KeybindingAction::ToggleSidePanel));

        let tab_btn = |tab: SidePanelTab, label: &'static str, cx: &mut Context<Self>| {
            let sel = active_tab == tab;
            div()
                .id(SharedString::from(format!("side-panel-tab-{label}")))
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
                        this.side_panel_tab = tab;
                        if tab == SidePanelTab::Changes {
                            this.refresh_git_changes(cx);
                        } else {
                            cx.notify();
                        }
                    }),
                )
                .child(label)
        };

        let body = match active_tab {
            SidePanelTab::Browser => self.render_browser_tab(cx).into_any_element(),
            SidePanelTab::Changes => self.render_changes_tab(spin_rad, cx).into_any_element(),
            SidePanelTab::Activity => self.render_activity_tab(spin_rad, cx).into_any_element(),
        };
        let panel_w = self.effective_side_panel_width();

        div()
            .relative()
            .w(px(panel_w))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(theme.sidebar))
            .border_l_1()
            .border_color(if self.side_panel_resizing {
                rgb(theme.accent)
            } else {
                rgb(theme.border_subtle)
            })
            .flex()
            .flex_col()
            // Invisible left-edge drag handle for smooth resizing.
            .child(
                div()
                    .id("side-panel-resize-handle")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(5.0))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.side_panel_resizing = true;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .px_3()
                    .border_b_1()
                    .border_color(rgb(theme.border_subtle))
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
                            .gap_1()
                            .child(tab_btn(SidePanelTab::Browser, "Browser", cx))
                            .child(tab_btn(SidePanelTab::Changes, "Changes", cx))
                            .child(tab_btn(SidePanelTab::Activity, "Activity", cx)),
                    )
                    .child(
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
                                    .bg(rgb(theme.surface_raised))
                                    .text_size(px(10.0))
                                    .text_color(rgb(theme.text_faint))
                                    .child(shortcut),
                            )
                            .child(
                                icon_btn_hover("side-panel-close", 22.0, theme.row_hover)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| this.toggle_side_panel(cx)),
                                    )
                                    .child(icon(Icon::X, 12.5, theme.text_muted)),
                            ),
                    ),
            )
            .child(body)
    }

    fn render_browser_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let st = &self.browser_state;
        let current_url = st
            .url
            .clone()
            .or_else(|| self.browser_requested_url.clone())
            .unwrap_or_default();
        let has_url = !current_url.is_empty();
        let can_back = st.can_go_back;
        let can_forward = st.can_go_forward;
        let is_loading = st.is_loading;
        let progress = st.estimated_progress as f32;
        let copy_url = current_url.clone();
        let ext_url = current_url.clone();
        let nav_icon_col = |enabled: bool| {
            if enabled {
                theme.text_muted
            } else {
                theme.text_faint
            }
        };

        let toolbar = div()
            .flex_shrink_0()
            .w_full()
            .px_2p5()
            .py_1p5()
            .bg(rgb(theme.surface))
            .border_b_1()
            .border_color(rgb(theme.border_subtle))
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .child(
                icon_btn_hover("browser-back", 24.0, theme.row_hover)
                    .opacity(if can_back { 1.0 } else { 0.45 })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if let Some(b) = &this.side_browser {
                                b.go_back();
                                this.ensure_anim_loop(cx);
                                cx.notify();
                            }
                        }),
                    )
                    .child(icon(Icon::ArrowLeft, 13.0, nav_icon_col(can_back))),
            )
            .child(
                icon_btn_hover("browser-forward", 24.0, theme.row_hover)
                    .opacity(if can_forward { 1.0 } else { 0.45 })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if let Some(b) = &this.side_browser {
                                b.go_forward();
                                this.ensure_anim_loop(cx);
                                cx.notify();
                            }
                        }),
                    )
                    .child(icon(Icon::ArrowRight, 13.0, nav_icon_col(can_forward))),
            )
            .child(
                icon_btn_hover("browser-reload", 24.0, theme.row_hover)
                    .opacity(if has_url { 1.0 } else { 0.45 })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if let Some(b) = &this.side_browser {
                                if is_loading {
                                    b.stop_loading();
                                } else {
                                    b.reload();
                                }
                                this.ensure_anim_loop(cx);
                                cx.notify();
                            }
                        }),
                    )
                    .child(icon(
                        if is_loading { Icon::X } else { Icon::RefreshCw },
                        12.0,
                        nav_icon_col(has_url),
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(26.0))
                    .px_2()
                    .rounded_md()
                    .bg(rgb(theme.input_bg))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(icon(Icon::Globe, 11.5, theme.text_faint))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.browser_url_input.clone()),
                    ),
            )
            .child(
                icon_btn_hover("browser-copy-url", 24.0, theme.row_hover)
                    .opacity(if has_url { 1.0 } else { 0.45 })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if !copy_url.is_empty() {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
                                this.show_toast("Copied URL.", false, cx);
                            }
                        }),
                    )
                    .child(icon(Icon::Copy, 12.0, nav_icon_col(has_url))),
            )
            .child(
                icon_btn_hover("browser-open-external", 24.0, theme.row_hover)
                    .opacity(if has_url { 1.0 } else { 0.45 })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_, _, _, _| {
                            if !ext_url.is_empty() {
                                open_link_target_external(&ext_url);
                            }
                        }),
                    )
                    .child(icon(Icon::ExternalLink, 12.5, nav_icon_col(has_url))),
            );

        let progress_bar = is_loading.then(|| {
            div()
                .flex_shrink_0()
                .w_full()
                .h(px(2.0))
                .bg(rgb(theme.border_subtle))
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(progress.clamp(0.08, 1.0)))
                        .bg(rgb(theme.accent)),
                )
        });

        let viewport = if let Some(browser) = &self.side_browser {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(browser.native_view())
                .into_any_element()
        } else {
            let hint_line = match (
                self.appearance.link_open_target(),
                self.appearance.cmd_click_inverts_link_target(),
            ) {
                (LinkOpenTarget::SidePanel, true) => {
                    "Click any link in chat to preview it here, or ⌘+Click for your default browser."
                }
                (LinkOpenTarget::DefaultBrowser, true) => {
                    "⌘+Click any link in chat to preview it here, or enter a URL above."
                }
                _ => "Click a link in chat or enter a URL above to browse inside Dive.",
            };
            div()
                .flex_1()
                .min_h_0()
                .p_6()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2p5()
                .child(icon(Icon::Globe, 24.0, theme.text_faint))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.text_secondary))
                        .child("Integrated Browser"),
                )
                .child(
                    div()
                        .max_w(px(280.0))
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(hint_line),
                )
                .when_some(self.browser_error.clone(), |el, err| {
                    el.child(
                        div()
                            .max_w(px(300.0))
                            .text_size(px(11.0))
                            .text_color(rgb(theme.error))
                            .child(err),
                    )
                })
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .when_some(progress_bar, |el, bar| el.child(bar))
            .child(viewport)
    }

    fn render_changes_tab(&self, spin_rad: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        if self.effective_project_dir().is_none() {
            return div()
                .flex_1()
                .p_4()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(icon(Icon::FileDiff, 20.0, theme.text_faint))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child("Attach a project to inspect Git changes."),
                )
                .into_any_element();
        }

        let mut file_rows = div().flex().flex_col().gap_0p5();
        if self.git_changes.is_empty() && !self.loading_git_changes {
            file_rows = file_rows.child(
                div()
                    .px_2()
                    .py_3()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("Working tree clean — no uncommitted changes."),
            );
        } else {
            for f in &self.git_changes {
                let sel = self.selected_diff_file.as_deref() == Some(f.path.as_str());
                let path = f.path.clone();
                let col = match f.status.as_str() {
                    "??" | "A" => theme.success,
                    "D" => theme.error,
                    _ => theme.warning,
                };
                file_rows = file_rows.child(
                    div()
                        .id(SharedString::from(format!("diff-file-{}", f.path)))
                        .w_full()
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
                                this.load_git_file_diff(path.clone(), cx)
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
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(18.0))
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(col))
                                        .child(f.status.clone()),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(if sel {
                                            rgb(theme.text)
                                        } else {
                                            rgb(theme.text_secondary)
                                        })
                                        .child(f.path.clone()),
                                ),
                        )
                        .when(f.added > 0 || f.removed > 0, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .gap_1()
                                    .text_size(px(10.0))
                                    .when(f.added > 0, |e| {
                                        e.child(
                                            div()
                                                .text_color(rgb(theme.success))
                                                .child(format!("+{}", f.added)),
                                        )
                                    })
                                    .when(f.removed > 0, |e| {
                                        e.child(
                                            div()
                                                .text_color(rgb(theme.error))
                                                .child(format!("-{}", f.removed)),
                                        )
                                    }),
                            )
                        }),
                );
            }
        }

        let code_font = SharedString::from(self.appearance.code_font().to_string());
        let code_size = (self.appearance.config.code_font_size as f32 - 1.0).max(9.5);
        let mut diff_col = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .font_family(code_font);
        if self.loading_git_diff {
            diff_col = diff_col.child(
                div()
                    .p_2()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("Loading diff..."),
            );
        } else if self.selected_diff_file.is_some() {
            let parsed = crate::diff::parse_unified_diff(
                self.selected_diff_file.clone(),
                &self.selected_diff_text,
            );
            diff_col = diff_col.child(crate::diff::render_panel_diff_lines(
                &parsed,
                theme,
                self.appearance.code_font(),
                code_size,
                600,
            ));
        }

        div()
            .flex_1()
            .min_h_0()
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
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .min_w_0()
                            .gap_1p5()
                            .child(icon(Icon::GitBranch, 12.5, theme.accent))
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text_secondary))
                                    .child(self.git_branch.clone().unwrap_or_else(|| "git".into())),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.text_muted))
                                    .child(format!("({})", self.git_changes.len())),
                            ),
                    )
                    .child(
                        icon_btn_hover("side-panel-refresh-git", 22.0, theme.row_hover)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.refresh_git_changes(cx)),
                            )
                            .child(if self.loading_git_changes {
                                icon_rotated(Icon::Loader, 12.0, theme.accent, spin_rad)
                            } else {
                                icon(Icon::RefreshCw, 12.0, theme.text_muted)
                            }),
                    ),
            )
            .child(
                div()
                    .id("side-panel-files-scroll")
                    .max_h(px(210.0))
                    .flex_shrink_0()
                    .overflow_y_scroll()
                    .p_2()
                    .border_b_1()
                    .border_color(rgb(theme.border_subtle))
                    .child(file_rows),
            )
            .child(
                div()
                    .id("side-panel-diff-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .bg(rgb(theme.code_bg))
                    .py_2()
                    .child(diff_col),
            )
            .into_any_element()
    }

    fn render_task_row(
        theme: crate::appearance::ThemePalette,
        item: &SessionTaskItem,
        spin_rad: f32,
    ) -> impl IntoElement {
        let (ic, text_col, weight) = match item.status.as_str() {
            "completed" => (
                icon(Icon::CircleCheck, 12.0, theme.success).into_any_element(),
                theme.text_faint,
                FontWeight::NORMAL,
            ),
            "in_progress" => (
                icon_rotated(Icon::Loader, 12.0, theme.accent, spin_rad).into_any_element(),
                theme.text,
                FontWeight::MEDIUM,
            ),
            _ => (
                icon(Icon::CircleDashed, 12.0, theme.text_faint).into_any_element(),
                theme.text_muted,
                FontWeight::NORMAL,
            ),
        };
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap_1p5()
            .py(px(2.0))
            .child(div().pt(px(1.5)).flex_shrink_0().child(ic))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.0))
                    .line_height(px(15.0))
                    .font_weight(weight)
                    .text_color(rgb(text_col))
                    .child(item.content.clone()),
            )
    }

    fn render_subagent_row(
        &self,
        id_prefix: &str,
        sub: &dive_proto::SubagentActivity,
        spin_rad: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme();
        let is_selected = self
            .viewing_subagent
            .as_ref()
            .is_some_and(|v| v.child_thread_id == sub.child_thread_id);
        let is_running = sub.status == dive_proto::SubagentRunStatus::Running;
        let status_ic = match sub.status {
            dive_proto::SubagentRunStatus::Running => {
                icon_rotated(Icon::Loader, 11.5, theme.accent, spin_rad).into_any_element()
            }
            dive_proto::SubagentRunStatus::Completed => {
                icon(Icon::CircleCheck, 11.5, theme.success).into_any_element()
            }
            dive_proto::SubagentRunStatus::Failed => {
                icon(Icon::AlertTriangle, 11.5, theme.error).into_any_element()
            }
            dive_proto::SubagentRunStatus::Cancelled => {
                icon(Icon::Square, 9.5, theme.text_faint).into_any_element()
            }
        };
        let mode_short = if sub.mode == "workspace" { "ws" } else { "ro" };
        let mut meta_parts = Vec::new();
        if sub.steps > 0 {
            meta_parts.push(format!(
                "{} {}",
                sub.steps,
                if sub.steps == 1 { "step" } else { "steps" }
            ));
        }
        if sub.completion_tokens > 0 {
            meta_parts.push(format!(
                "{} tok",
                format_compact_tokens(sub.completion_tokens)
            ));
        }
        if sub.elapsed_ms > 0 || !is_running {
            meta_parts.push(format_subagent_elapsed_ms(sub.elapsed_ms));
        }
        if is_running && let Some(act) = sub.last_activity.as_deref() {
            meta_parts.push(clip_one_line(act, 28));
        }
        let meta_line = if meta_parts.is_empty() {
            subagent_status_label(sub.status).to_string()
        } else {
            meta_parts.join(" · ")
        };

        let open_target = sub.clone();
        let cancel_id = sub.subagent_id.clone();

        div()
            .id(SharedString::from(format!(
                "{id_prefix}-{}",
                sub.subagent_id
            )))
            .px_2()
            .py_1p5()
            .rounded_lg()
            .cursor_pointer()
            .bg(if is_selected {
                rgb(theme.row_active)
            } else {
                rgba(0x00000000)
            })
            .border_1()
            .border_color(if is_selected {
                rgb(theme.border_strong)
            } else {
                rgba(0x00000000)
            })
            .hover(move |s| {
                s.bg(if is_selected {
                    rgb(theme.row_active)
                } else {
                    rgb(theme.row_hover)
                })
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_subagent_view(open_target.clone(), cx);
                }),
            )
            .flex()
            .flex_col()
            .gap(px(2.0))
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
                            .min_w_0()
                            .gap_1p5()
                            .child(status_ic)
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text))
                                    .child(sub.subagent_id.clone()),
                            )
                            .child(
                                div()
                                    .px_1()
                                    .py(px(0.5))
                                    .rounded_sm()
                                    .bg(rgb(theme.surface_raised))
                                    .text_size(px(9.5))
                                    .text_color(rgb(theme.text_muted))
                                    .child(mode_short),
                            )
                            .when(sub.background, |el| {
                                el.child(
                                    div()
                                        .px_1()
                                        .py(px(0.5))
                                        .rounded_sm()
                                        .bg(rgb(theme.accent_surface))
                                        .text_size(px(9.5))
                                        .text_color(rgb(theme.accent))
                                        .child("bg"),
                                )
                            }),
                    )
                    .child(if is_running {
                        div()
                            .id(SharedString::from(format!(
                                "{id_prefix}-stop-{}",
                                sub.subagent_id
                            )))
                            .size(px(18.0))
                            .rounded_md()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(theme.error_surface)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.cancel_subagent(cancel_id.clone(), cx);
                                }),
                            )
                            .child(icon(Icon::Square, 8.5, theme.error))
                            .into_any_element()
                    } else {
                        icon(Icon::ChevronRight, 11.0, theme.text_faint).into_any_element()
                    }),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(rgb(theme.text_secondary))
                    .child(sub.task.clone()),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(10.0))
                    .text_color(if is_running {
                        rgb(theme.accent)
                    } else {
                        rgb(theme.text_faint)
                    })
                    .child(meta_line),
            )
    }

    fn render_activity_tab(&self, spin_rad: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let tasks = self.active_session_tasks();
        let subagents = self.active_session_subagents();
        let mut rows = div().flex().flex_col().gap_2().p_3();

        if !tasks.is_empty() {
            let done = tasks.iter().filter(|t| t.status == "completed").count();
            let total = tasks.len();
            let pct = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
            let mut card = div()
                .p_2p5()
                .rounded_lg()
                .bg(rgb(theme.surface))
                .border_1()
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
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.text))
                                .child("Tasks"),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py(px(1.0))
                                .rounded_full()
                                .bg(rgb(theme.surface_raised))
                                .text_size(px(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if done == total {
                                    rgb(theme.success)
                                } else {
                                    rgb(theme.text_muted)
                                })
                                .child(format!("{done}/{total}")),
                        ),
                )
                .child(
                    div()
                        .h(px(2.5))
                        .w_full()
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
                );
            for item in &tasks {
                card = card.child(Self::render_task_row(theme, item, spin_rad));
            }
            rows = rows.child(card);
        }

        if !subagents.is_empty() {
            let running = subagents
                .iter()
                .filter(|s| s.status == dive_proto::SubagentRunStatus::Running)
                .count();
            let mut card = div()
                .p_2()
                .rounded_lg()
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border_subtle))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .px_1()
                        .pb_0p5()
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
                                .child(icon(Icon::Sparkles, 12.0, theme.accent))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.text))
                                        .child("Subagents"),
                                ),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py(px(1.0))
                                .rounded_full()
                                .bg(if running > 0 {
                                    rgb(theme.accent_surface)
                                } else {
                                    rgb(theme.surface_raised)
                                })
                                .text_size(px(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if running > 0 {
                                    rgb(theme.accent)
                                } else {
                                    rgb(theme.text_muted)
                                })
                                .child(if running > 0 {
                                    format!("{running} active")
                                } else {
                                    format!("{}", subagents.len())
                                }),
                        ),
                );
            for sub in &subagents {
                card = card.child(self.render_subagent_row("act-sub", sub, spin_rad, cx));
            }
            rows = rows.child(card);
        }

        let mut count = 0usize;
        for ev in &self.events {
            match ev {
                ThreadEvent::ToolInvoked {
                    call, timestamp, ..
                } => {
                    count += 1;
                    rows = rows.child(
                        div()
                            .p_2p5()
                            .rounded_lg()
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(rgb(theme.border))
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
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.accent))
                                            .child(call.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(theme.text_faint))
                                            .child(format_message_timestamp(*timestamp)),
                                    ),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.text_muted))
                                    .child(call.arguments_json.clone()),
                            ),
                    );
                }
                ThreadEvent::ToolCompleted { result, .. } => {
                    count += 1;
                    let (bg, border, col, ic) = if result.is_error {
                        (
                            theme.error_surface,
                            theme.error,
                            theme.error,
                            Icon::AlertTriangle,
                        )
                    } else {
                        (
                            theme.surface_raised,
                            theme.border_subtle,
                            theme.success,
                            Icon::Check,
                        )
                    };
                    rows = rows.child(
                        div()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(bg))
                            .border_1()
                            .border_color(rgb(border))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(10.5))
                                    .text_color(rgb(col))
                                    .child(icon(ic, 11.0, col))
                                    .child(format!(
                                        "{} {}",
                                        result.name,
                                        if result.is_error { "error" } else { "result" }
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.text_muted))
                                    .child(take_chars(&result.output, 160)),
                            ),
                    );
                }
                _ => {}
            }
        }
        if count == 0 && tasks.is_empty() && subagents.is_empty() {
            rows = rows.child(
                div()
                    .py_6()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("No tasks, subagents, or tool activity in this session yet."),
            );
        }
        div()
            .id("side-panel-activity-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(rows)
    }

    pub(super) fn workspace_card_can_dock(&self) -> bool {
        let right_w = if self.side_panel_open {
            self.effective_side_panel_width()
        } else {
            0.0
        };
        let avail = self.window_width_px - self.sidebar_width_px - right_w;
        avail >= 1140.0
    }

    pub(super) fn refresh_workspace_info(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.effective_project_dir() else {
            self.workspace_info.loaded_root = None;
            self.workspace_info.branch = None;
            self.workspace_info.pr = None;
            self.workspace_info.added_lines = 0;
            self.workspace_info.removed_lines = 0;
            self.workspace_info.changed_files = 0;
            self.workspace_info.scripts.clear();
            cx.notify();
            return;
        };
        let target_root = root.clone();
        self.workspace_info.loaded_root = Some(root.clone());
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    let git = |args: &[&str]| {
                        Command::new("git")
                            .args(args)
                            .current_dir(&root)
                            .output()
                            .ok()
                            .filter(|o| o.status.success())
                            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    };
                    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"])
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let changed_files = git(&["status", "--porcelain=v1"])
                        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
                        .unwrap_or(0);
                    let (mut added, mut removed) = (0usize, 0usize);
                    for args in [
                        &["diff", "--numstat"][..],
                        &["diff", "--cached", "--numstat"][..],
                    ] {
                        if let Some(out) = git(args) {
                            for line in out.lines() {
                                let parts: Vec<&str> = line.split('\t').collect();
                                if parts.len() >= 3 {
                                    added += parts[0].parse::<usize>().unwrap_or(0);
                                    removed += parts[1].parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                    }
                    let pr = Command::new("gh")
                        .args(["pr", "view", "--json", "number,title,isDraft,state,url"])
                        .current_dir(&root)
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
                        .and_then(|v| {
                            let number = v.get("number")?.as_u64()?;
                            let title = v.get("title")?.as_str()?.to_string();
                            let url = v.get("url")?.as_str()?.to_string();
                            let state = v.get("state").and_then(|s| s.as_str()).unwrap_or("OPEN");
                            let is_draft =
                                v.get("isDraft").and_then(|b| b.as_bool()).unwrap_or(false);
                            let badge = if state.eq_ignore_ascii_case("MERGED") {
                                "Merged"
                            } else if state.eq_ignore_ascii_case("CLOSED") {
                                "Closed"
                            } else if is_draft {
                                "Draft"
                            } else {
                                "Ready"
                            }
                            .to_string();
                            Some(WorkspacePrInfo {
                                number,
                                title,
                                badge,
                                url,
                            })
                        });
                    let scripts = detect_project_scripts(&root);
                    (branch, pr, added, removed, changed_files, scripts)
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                if app.workspace_info.loaded_root.as_ref() == Some(&target_root) {
                    app.workspace_info.branch = fetched.0;
                    app.workspace_info.pr = fetched.1;
                    app.workspace_info.added_lines = fetched.2;
                    app.workspace_info.removed_lines = fetched.3;
                    app.workspace_info.changed_files = fetched.4;
                    app.workspace_info.scripts = fetched.5;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn open_project_in_finder(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.effective_project_dir() else {
            self.show_toast("Attach a project folder first.", false, cx);
            return;
        };
        let _ = Command::new("open").arg(dir).spawn();
        self.workspace_card_popover_open = false;
        cx.notify();
    }

    pub(super) fn open_project_in_editor(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.effective_project_dir() else {
            self.show_toast("Attach a project folder first.", false, cx);
            return;
        };
        let (label, app_name) = self.workspace_info.current_editor();
        let res = if app_name == "Finder" {
            Command::new("open").arg(&dir).spawn()
        } else {
            Command::new("open")
                .args(["-a", app_name])
                .arg(&dir)
                .spawn()
        };
        self.workspace_card_popover_open = false;
        if let Err(e) = res {
            self.show_toast(format!("Failed to open in {label}: {e}"), true, cx);
        } else {
            self.show_toast(format!("Opened project in {label}."), false, cx);
        }
    }

    pub(super) fn cycle_workspace_editor(&mut self, cx: &mut Context<Self>) {
        if self.workspace_info.editors.len() > 1 {
            self.workspace_info.selected_editor =
                (self.workspace_info.selected_editor + 1) % self.workspace_info.editors.len();
            cx.notify();
        }
    }

    pub(super) fn run_project_script(
        &mut self,
        cmd: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace_card_popover_open = false;
        self.workspace_scripts_expanded = false;
        self.send_to_terminal(&format!("{cmd}\r"), w, cx);
    }

    pub(super) fn trigger_commit_and_push(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.workspace_card_popover_open = false;
        if self.workspace_info.changed_files == 0 {
            self.send_to_terminal("git push\r", w, cx);
        } else {
            self.send_to_terminal("git add -A && git commit -s -S -m \"", w, cx);
        }
    }

    pub(super) fn render_workspace_info_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme();
        let info = &self.workspace_info;
        let has_proj = self.effective_project_dir().is_some();
        let (editor_label, _) = info.current_editor();
        let multi_editors = info.editors.len() > 1;
        let branch_label = info
            .branch
            .clone()
            .or_else(|| self.git_branch.clone())
            .unwrap_or_else(|| {
                if has_proj {
                    "no git repo".into()
                } else {
                    "No Project".into()
                }
            });

        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let max_card_h = (self.window_height_px - 96.0).max(280.0);
        let mut card = div()
            .id("workspace-context-card")
            .occlude()
            .w(px(262.0))
            .max_h(px(max_card_h))
            .overflow_y_scroll()
            .p_2()
            .rounded_xl()
            .bg(rgb(theme.surface_overlay))
            .border_1()
            .border_color(rgb(theme.border_strong))
            .shadow_xl()
            .flex()
            .flex_col()
            .gap_0p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // Row 1: Hostname + Open Folder
            .child(
                div()
                    .px_2()
                    .py_1p5()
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
                            .min_w_0()
                            .gap_2()
                            .child(icon(Icon::Laptop, 13.5, theme.text_muted))
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .child(info.host_name.clone()),
                            ),
                    )
                    .child(
                        icon_btn_hover("ws-card-open-folder", 22.0, theme.row_hover)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.open_project_in_finder(cx)),
                            )
                            .child(icon(Icon::Folder, 13.0, theme.text_muted)),
                    ),
            )
            // Row 2: Open in Editor + cycle chevron
            .child(
                div()
                    .id("ws-card-open-editor")
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.open_project_in_editor(cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .min_w_0()
                            .gap_2()
                            .child(icon(Icon::Code, 13.5, theme.accent))
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text))
                                    .child(format!("Open in {editor_label}")),
                            ),
                    )
                    .when(multi_editors, |el| {
                        el.child(
                            icon_btn_hover("ws-card-cycle-editor", 20.0, theme.row_hover)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cycle_workspace_editor(cx);
                                    }),
                                )
                                .child(icon(Icon::ChevronDown, 12.0, theme.text_muted)),
                        )
                    }),
            )
            // Row 3: Run / Add project script
            .child(
                div()
                    .id("ws-card-scripts-toggle")
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            if this.workspace_info.scripts.is_empty() {
                                this.workspace_card_popover_open = false;
                                if !this.terminal_open {
                                    this.toggle_terminal(w, cx);
                                }
                            } else {
                                this.workspace_scripts_expanded = !this.workspace_scripts_expanded;
                                cx.notify();
                            }
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::Plus, 13.0, theme.text_muted))
                            .child(div().text_xs().text_color(rgb(theme.text_secondary)).child(
                                if info.scripts.is_empty() {
                                    "Run project script"
                                } else {
                                    "Project scripts"
                                },
                            )),
                    )
                    .when(!info.scripts.is_empty(), |el| {
                        el.child(icon(
                            if self.workspace_scripts_expanded {
                                Icon::ChevronDown
                            } else {
                                Icon::ChevronRight
                            },
                            11.5,
                            theme.text_faint,
                        ))
                    }),
            );

        if self.workspace_scripts_expanded && !info.scripts.is_empty() {
            let mut s_list = div().pl_4().pr_1().py_0p5().flex().flex_col().gap_0p5();
            for (idx, (name, cmd)) in info.scripts.iter().enumerate() {
                let run_cmd = cmd.clone();
                s_list = s_list.child(
                    div()
                        .id(SharedString::from(format!("ws-script-{idx}")))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, w, cx| {
                                this.run_project_script(run_cmd.clone(), w, cx);
                            }),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.0))
                                .text_color(rgb(theme.text_secondary))
                                .child(name.clone()),
                        )
                        .child(icon(Icon::Terminal, 11.0, theme.text_faint)),
                );
            }
            card = card.child(s_list);
        }

        if has_proj {
            card = card
                .child(divider(theme))
                // Row 4: Git branch + refresh
                .child(
                    div()
                        .id("ws-card-branch")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.refresh_workspace_info(cx);
                                this.refresh_worktrees(cx);
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .min_w_0()
                                .gap_2()
                                .child(icon(Icon::GitBranch, 13.0, theme.text_muted))
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.text))
                                        .child(branch_label),
                                ),
                        )
                        .child(icon(Icon::RefreshCw, 11.0, theme.text_faint)),
                );

            // Row 4b: Isolated worktree badge (when active thread runs in a linked Git worktree)
            if let Some(active_t) = self.active_thread_summary()
                && active_t.is_isolated_worktree()
                && let Some(wt_path) = active_t.worktree.clone()
            {
                let short_wt = std::path::Path::new(&wt_path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| wt_path.clone());
                card = card.child(
                    div()
                        .id("ws-card-active-worktree")
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(theme.accent_surface))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(wt_path.clone()));
                                this.show_toast("Copied worktree path to clipboard.", false, cx);
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.accent))
                                .child(format!("Worktree · {short_wt}")),
                        )
                        .child(icon(Icon::Copy, 10.5, theme.accent)),
                );
            }

            // Row 4c: Worktrees section (list / switch / create / remove Git worktrees)
            let wt_count = self
                .worktrees_snapshot
                .as_ref()
                .map(|s| s.worktrees.len())
                .unwrap_or(0);
            let wt_expanded = self.workspace_worktrees_expanded;
            card = card.child(
                div()
                    .id("ws-card-worktrees-toggle")
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.workspace_worktrees_expanded = !this.workspace_worktrees_expanded;
                            if this.workspace_worktrees_expanded {
                                this.refresh_worktrees(cx);
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::GitBranch, 13.0, theme.accent))
                            .child(div().text_xs().text_color(rgb(theme.text_secondary)).child(
                                if wt_count > 0 {
                                    format!("Worktrees ({wt_count})")
                                } else {
                                    "Worktrees".into()
                                },
                            )),
                    )
                    .child(icon(
                        if wt_expanded {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        },
                        11.5,
                        theme.text_faint,
                    )),
            );

            if wt_expanded {
                let default_base = self
                    .worktrees_snapshot
                    .as_ref()
                    .and_then(|s| s.default_branch.clone());
                let cur_dir = self
                    .effective_project_dir()
                    .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
                let mut wt_col = div().pl_3().pr_1().py_0p5().flex().flex_col().gap_0p5();
                wt_col = wt_col.child(
                    div()
                        .id("ws-card-new-worktree-session")
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.accent))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.start_new_worktree_session(
                                    DraftWorktreeTarget::NewWorktree {
                                        base_ref: default_base.clone(),
                                    },
                                    cx,
                                );
                            }),
                        )
                        .child(icon(Icon::Plus, 11.5, theme.accent))
                        .child("New worktree session"),
                );

                if let Some(snap) = &self.worktrees_snapshot {
                    let repo_root = snap.repo_root.clone();
                    for (widx, wt) in snap.worktrees.iter().enumerate() {
                        let wt_canon = std::fs::canonicalize(&wt.path)
                            .unwrap_or_else(|_| PathBuf::from(&wt.path));
                        let is_current = cur_dir.as_ref().is_some_and(|c| c == &wt_canon);
                        let label = wt
                            .branch
                            .clone()
                            .unwrap_or_else(|| format!("detached ({})", wt.head_sha));
                        let target = if wt.is_main {
                            DraftWorktreeTarget::Local
                        } else {
                            DraftWorktreeTarget::ExistingWorktree {
                                path: wt.path.clone(),
                                branch: wt.branch.clone(),
                                managed: wt.is_managed,
                            }
                        };
                        let can_remove = !wt.is_main && !is_current;
                        let rm_repo = repo_root.clone();
                        let rm_path = wt.path.clone();
                        let rm_delete_branch = wt.is_managed;
                        wt_col = wt_col.child(
                            div()
                                .id(SharedString::from(format!("ws-card-wt-{widx}")))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(if is_current {
                                    rgb(theme.row_active)
                                } else {
                                    rgba(0x00000000)
                                })
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_1p5()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.start_new_worktree_session(target.clone(), cx);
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
                                        .child(icon(
                                            if wt.is_main {
                                                Icon::Laptop
                                            } else {
                                                Icon::GitBranch
                                            },
                                            11.0,
                                            if is_current {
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
                                                .text_color(if is_current {
                                                    rgb(theme.text)
                                                } else {
                                                    rgb(theme.text_secondary)
                                                })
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
                                                    .size(px(5.5))
                                                    .rounded_full()
                                                    .bg(rgb(theme.warning)),
                                            )
                                        })
                                        .when(is_current, |el| {
                                            el.child(icon(Icon::Check, 10.5, theme.accent))
                                        })
                                        .when(can_remove, |el| {
                                            el.child(
                                                icon_btn_hover(
                                                    format!("ws-card-wt-rm-{widx}"),
                                                    18.0,
                                                    theme.error_surface,
                                                )
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.remove_worktree_action(
                                                            rm_repo.clone(),
                                                            rm_path.clone(),
                                                            false,
                                                            rm_delete_branch,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(icon(Icon::Trash, 10.5, theme.text_faint)),
                                            )
                                        }),
                                ),
                        );
                    }
                } else if self.loading_worktrees {
                    wt_col = wt_col.child(
                        div()
                            .px_2()
                            .py_1()
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_faint))
                            .child("Loading worktrees…"),
                    );
                } else {
                    wt_col = wt_col.child(
                        div()
                            .px_2()
                            .py_1()
                            .text_size(px(10.5))
                            .text_color(rgb(theme.text_faint))
                            .child("Not a Git repository"),
                    );
                }
                card = card.child(wt_col);
            }

            // Row 5: Pull Request (when open PR exists for current branch)
            if let Some(pr) = &info.pr {
                let pr_url = pr.url.clone();
                let (badge_bg, badge_fg) = match pr.badge.as_str() {
                    "Draft" => (theme.row_active, theme.text_muted),
                    "Merged" => (theme.accent_surface, theme.accent),
                    "Closed" => (theme.error_surface, theme.error),
                    _ => (theme.row_active, theme.text_secondary),
                };
                card = card.child(
                    div()
                        .id("ws-card-pr")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, w, cx| {
                                this.workspace_card_popover_open = false;
                                this.open_link_with_modifiers(&pr_url, ev.modifiers, w, cx);
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap_2()
                                .child(div().pt_0p5().child(icon(
                                    Icon::GitPullRequest,
                                    13.0,
                                    theme.text_muted,
                                )))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(rgb(theme.text))
                                        .child(pr.title.clone()),
                                ),
                        )
                        .child(
                            div()
                                .pl_5()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(rgb(theme.text_muted))
                                        .child(format!("#{}", pr.number)),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_md()
                                        .bg(rgb(badge_bg))
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(badge_fg))
                                        .child(pr.badge.clone()),
                                ),
                        ),
                );
            }

            // Row 6: Commit & push
            card = card
                .child(
                    div()
                        .id("ws-card-commit-push")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, w, cx| this.trigger_commit_and_push(w, cx)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(icon(Icon::GitCommit, 13.5, theme.text_muted))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text))
                                        .child("Commit & push"),
                                ),
                        )
                        .child(icon(Icon::ChevronRight, 11.5, theme.text_faint)),
                )
                // Row 7: Changes (+N -M) -> opens Right Side Panel Changes tab
                .child(
                    div()
                        .id("ws-card-changes")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.row_hover)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.workspace_card_popover_open = false;
                                this.side_panel_tab = SidePanelTab::Changes;
                                if !this.side_panel_open {
                                    this.toggle_side_panel(cx);
                                } else {
                                    this.refresh_git_changes(cx);
                                }
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(icon(Icon::FileDiff, 13.0, theme.text_muted))
                                .child(
                                    div().text_xs().text_color(rgb(theme.text)).child("Changes"),
                                ),
                        )
                        .child(if info.added_lines > 0 || info.removed_lines > 0 {
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .child(
                                    div()
                                        .text_color(rgb(theme.success))
                                        .child(format!("+{}", info.added_lines)),
                                )
                                .child(
                                    div()
                                        .text_color(rgb(theme.error))
                                        .child(format!("-{}", info.removed_lines)),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(theme.text_faint))
                                .child("Clean")
                                .into_any_element()
                        }),
                );
        }

        // Session Tasks section (rendered only while the turn is running and has incomplete items)
        let tasks = self.active_session_tasks();
        let tasks_done = tasks.iter().filter(|t| t.status == "completed").count();
        if self.is_active_thread_running() && !tasks.is_empty() && tasks_done < tasks.len() {
            let done = tasks_done;
            let total = tasks.len();
            let pct = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
            let collapsed = self.workspace_tasks_collapsed;
            card = card.child(divider(theme)).child(
                div()
                    .id("ws-card-tasks-header")
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.workspace_tasks_collapsed = !this.workspace_tasks_collapsed;
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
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
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text_muted))
                                    .child("Tasks"),
                            ),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py(px(0.5))
                            .rounded_full()
                            .bg(rgb(theme.surface_raised))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if done == total {
                                rgb(theme.success)
                            } else {
                                rgb(theme.text_muted)
                            })
                            .child(format!("{done}/{total}")),
                    ),
            );
            if !collapsed {
                let mut list = div().px_2().pb_1().flex().flex_col().gap_0p5().child(
                    div()
                        .mb_1()
                        .h(px(2.5))
                        .w_full()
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
                );
                for item in &tasks {
                    list = list.child(Self::render_task_row(theme, item, spin_rad));
                }
                card = card.child(list);
            }
        }

        // Session Subagents section (rendered only when the session has delegated subagents)
        let subagents = self.active_session_subagents();
        if !subagents.is_empty() {
            let running = subagents
                .iter()
                .filter(|s| s.status == dive_proto::SubagentRunStatus::Running)
                .count();
            let collapsed = self.workspace_subagents_collapsed;
            card = card.child(divider(theme)).child(
                div()
                    .id("ws-card-subagents-header")
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.row_hover)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.workspace_subagents_collapsed =
                                !this.workspace_subagents_collapsed;
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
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
                            .child(icon(Icon::Sparkles, 11.5, theme.accent))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.text_muted))
                                    .child("Subagents"),
                            ),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py(px(0.5))
                            .rounded_full()
                            .bg(if running > 0 {
                                rgb(theme.accent_surface)
                            } else {
                                rgb(theme.surface_raised)
                            })
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if running > 0 {
                                rgb(theme.accent)
                            } else {
                                rgb(theme.text_muted)
                            })
                            .child(if running > 0 {
                                format!("{running} active")
                            } else {
                                format!("{}", subagents.len())
                            }),
                    ),
            );
            if !collapsed {
                let mut list = div().flex().flex_col().gap_0p5();
                for sub in &subagents {
                    list = list.child(self.render_subagent_row("ws-sub", sub, spin_rad, cx));
                }
                card = card.child(list);
            }
        }

        card
    }
}

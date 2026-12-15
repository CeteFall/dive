use super::helpers::*;
use super::ui_kit::{divider, icon_btn};
use super::*;
use crate::icons::{Icon, icon, icon_rotated};
use crate::keybindings::{KeybindingAction, format_keystroke_display};
use crate::text_input::InputNavKey;
use dive_proto::ThreadEvent;
use gpui::{Context, Focusable, FontWeight, MouseButton, SharedString, Window, div, prelude::*, px, rgb, rgba};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;

impl DiveApp {
    pub(super) fn drain_terminal_events(&mut self, cx: &mut Context<Self>) {
        let (mut done, mut grew) = (false, false);
        if let Some(rx) = &self.terminal_rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    TerminalEvent::Output(chunk) => {
                        if let Some(last) = self.terminal_entries.last_mut() {
                            last.output.push_str(&chunk);
                            if last.output.len() > 64_000 {
                                let trim = last.output.len() - 48_000;
                                if let Some(nl) = last.output[trim..].find('\n') {
                                    last.output.drain(..trim + nl + 1);
                                }
                            }
                            grew = true;
                        }
                    }
                    TerminalEvent::Cwd(dir) if dir.is_dir() => self.terminal_cwd = dir,
                    TerminalEvent::Cwd(_) => {}
                    TerminalEvent::Finished(code) => {
                        if let Some(last) = self.terminal_entries.last_mut() {
                            last.running = false;
                            last.exit_code = code;
                        }
                        self.terminal_running_pid = None;
                        done = true;
                        grew = true;
                    }
                }
            }
        }
        if done {
            self.terminal_rx = None;
            self.refresh_workspace_info(cx);
            if self.side_panel_open && self.side_panel_tab == SidePanelTab::Changes {
                self.refresh_git_changes(cx);
            }
        }
        if grew {
            self.terminal_scroll.scroll_to_bottom();
        }
    }

    pub(super) fn toggle_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.terminal_open = !self.terminal_open;
        if self.terminal_open {
            if let Some(proj) = self.effective_project_dir() {
                if self.terminal_entries.is_empty() {
                    self.terminal_cwd = proj;
                }
            }
            w.focus(&self.terminal_input.focus_handle(cx), cx);
        } else {
            self.focus_prompt(w, cx);
        }
        cx.notify();
    }

    pub(super) fn on_toggle_terminal(&mut self, _: &ToggleTerminal, w: &mut Window, cx: &mut Context<Self>) {
        if self.recording_keybinding.is_none() {
            self.toggle_terminal(w, cx);
        }
    }

    pub(super) fn handle_terminal_history_nav(&mut self, key: InputNavKey, w: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_history.is_empty() {
            return;
        }
        match key {
            InputNavKey::Up => {
                let next = self
                    .terminal_history_idx
                    .map_or(self.terminal_history.len() - 1, |i| i.saturating_sub(1));
                self.terminal_history_idx = Some(next);
                let cmd = self.terminal_history[next].clone();
                self.terminal_input.update(cx, |i, cx| i.set_text(cmd, w, cx));
            }
            InputNavKey::Down => {
                let Some(curr) = self.terminal_history_idx else { return };
                if curr + 1 < self.terminal_history.len() {
                    self.terminal_history_idx = Some(curr + 1);
                    let cmd = self.terminal_history[curr + 1].clone();
                    self.terminal_input.update(cx, |i, cx| i.set_text(cmd, w, cx));
                } else {
                    self.terminal_history_idx = None;
                    self.terminal_input.update(cx, |i, cx| i.clear(w, cx));
                }
            }
            InputNavKey::Tab => {}
        }
    }

    pub(super) fn run_terminal_command(&mut self, raw: String, w: &mut Window, cx: &mut Context<Self>) {
        let cmd = raw.trim().to_string();
        if cmd.is_empty() {
            return;
        }
        self.terminal_input.update(cx, |i, cx| i.clear(w, cx));
        if self.terminal_history.last().map(String::as_str) != Some(cmd.as_str()) {
            self.terminal_history.push(cmd.clone());
            if self.terminal_history.len() > 100 {
                let excess = self.terminal_history.len() - 100;
                self.terminal_history.drain(..excess);
            }
        }
        self.terminal_history_idx = None;

        if cmd == "clear" {
            self.terminal_entries.clear();
            cx.notify();
            return;
        }
        if self.terminal_rx.is_some() {
            self.show_toast("A terminal command is already running. Stop it first.", true, cx);
            return;
        }

        let cwd = if self.terminal_cwd.is_dir() {
            self.terminal_cwd.clone()
        } else {
            self.effective_project_dir()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        };
        self.terminal_entries.push(TerminalEntry {
            command: cmd.clone(),
            cwd_display: shorten_home_path(&cwd.to_string_lossy()),
            output: String::new(),
            exit_code: None,
            running: true,
        });
        if self.terminal_entries.len() > 80 {
            let excess = self.terminal_entries.len() - 80;
            self.terminal_entries.drain(..excess);
        }

        let (tx, rx) = mpsc::channel::<TerminalEvent>();
        self.terminal_rx = Some(rx);
        self.terminal_scroll.scroll_to_bottom();
        self.ensure_anim_loop(cx);

        let sentinel = "__DIVE_TERM_PWD__";
        let wrapped = format!(
            "{{\n{cmd}\n}} 2>&1\n__dive_ec=$?\nprintf '\\n{sentinel}%s\\n' \"$PWD\"\nexit $__dive_ec"
        );
        match Command::new("/bin/zsh")
            .args(["-lc", &wrapped])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                self.terminal_running_pid = Some(child.id());
                let stdout = child.stdout.take();
                std::thread::spawn(move || {
                    if let Some(out) = stdout {
                        for line in BufReader::new(out).lines().map_while(Result::ok) {
                            if let Some(rest) = line.strip_prefix(sentinel) {
                                let _ = tx.send(TerminalEvent::Cwd(PathBuf::from(rest.trim())));
                            } else {
                                let _ = tx.send(TerminalEvent::Output(format!("{line}\n")));
                            }
                        }
                    }
                    let _ = tx.send(TerminalEvent::Finished(child.wait().ok().and_then(|s| s.code())));
                });
            }
            Err(err) => {
                if let Some(last) = self.terminal_entries.last_mut() {
                    last.output = format!("Failed to spawn shell: {err}\n");
                    last.running = false;
                    last.exit_code = Some(1);
                }
                self.terminal_rx = None;
                self.terminal_running_pid = None;
            }
        }
        cx.notify();
    }

    pub(super) fn stop_terminal_command(&mut self, cx: &mut Context<Self>) {
        if let Some(pid) = self.terminal_running_pid.take() {
            let pid_s = pid.to_string();
            let _ = Command::new("pkill").args(["-TERM", "-P", &pid_s]).status();
            let _ = Command::new("kill").args(["-TERM", &pid_s]).status();
            if let Some(last) = self.terminal_entries.last_mut() {
                last.output.push_str("\n^C (terminated)\n");
                last.running = false;
                last.exit_code = Some(130);
            }
            self.terminal_rx = None;
            cx.notify();
        }
    }

    pub(super) fn toggle_side_panel(&mut self, cx: &mut Context<Self>) {
        self.side_panel_open = !self.side_panel_open;
        if self.side_panel_open && self.side_panel_tab == SidePanelTab::Changes {
            self.refresh_git_changes(cx);
        }
        cx.notify();
    }

    pub(super) fn on_toggle_side_panel(&mut self, _: &ToggleSidePanel, _: &mut Window, cx: &mut Context<Self>) {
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
                    let status_out = git(&["status", "--porcelain=v1", "-uall"]).unwrap_or_default();

                    let mut numstat: HashMap<String, (usize, usize)> = HashMap::new();
                    for args in [&["diff", "--numstat"][..], &["diff", "--cached", "--numstat"][..]] {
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
                                status: if code.is_empty() { "M".into() } else { code.into() },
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
        let Some(root) = self.effective_project_dir() else { return };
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
        let cwd_label = shorten_home_path(&self.terminal_cwd.to_string_lossy());
        let is_running = self.terminal_rx.is_some();
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let shortcut = format_keystroke_display(self.keybindings.binding(KeybindingAction::ToggleTerminal));

        let mut rows = div().w_full().min_w_0().flex().flex_col().gap_2().font_family("Menlo");
        if self.terminal_entries.is_empty() {
            rows = rows.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(0x525866))
                    .child(format!("Integrated shell in {cwd_label} — type a command below and press Enter.")),
            );
        } else {
            for (idx, e) in self.terminal_entries.iter().enumerate() {
                let mut block = div()
                    .id(SharedString::from(format!("term-entry-{idx}")))
                    .w_full()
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
                            .text_size(px(11.5))
                            .child(div().flex_shrink_0().text_size(px(10.5)).text_color(rgb(0x525866)).child(e.cwd_display.clone()))
                            .child(div().flex_shrink_0().text_color(rgb(0x34d399)).child("$"))
                            .child(div().flex_1().min_w_0().font_weight(FontWeight::MEDIUM).text_color(rgb(0xf3f4f6)).child(e.command.clone()))
                            .when(e.running, |el| el.child(icon_rotated(Icon::Loader, 11.5, 0x60a5fa, spin_rad)))
                            .when_some(e.exit_code.filter(|&c| c != 0), |el, code| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .rounded_sm()
                                        .bg(rgb(0x3a1b20))
                                        .text_size(px(10.0))
                                        .text_color(rgb(0xfca5a5))
                                        .child(format!("exit {code}")),
                                )
                            }),
                    );
                if !e.output.is_empty() {
                    block = block.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .pl_3()
                            .text_size(px(11.5))
                            .text_color(rgb(0xb8beca))
                            .child(e.output.trim_end_matches('\n').to_string()),
                    );
                }
                rows = rows.child(block);
            }
        }

        div()
            .flex_shrink_0()
            .w_full()
            .h(px(220.0))
            .bg(rgb(0x0b0d12))
            .border_t_1()
            .border_color(rgb(0x1f222d))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(30.0))
                    .flex_shrink_0()
                    .px_3()
                    .border_b_1()
                    .border_color(rgb(0x181b24))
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
                            .child(icon(Icon::Terminal, 13.0, 0x38bdf8))
                            .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xe5e7eb)).child("Terminal"))
                            .child(div().min_w_0().truncate().text_size(px(11.0)).text_color(rgb(0x6b7280)).child(cwd_label)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap_1()
                            .when(is_running, |el| {
                                el.child(
                                    div()
                                        .id("term-stop-btn")
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(0x3a1b20))
                                        .hover(|s| s.bg(rgb(0x4c2128)))
                                        .cursor_pointer()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_size(px(10.5))
                                        .text_color(rgb(0xfca5a5))
                                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.stop_terminal_command(cx)))
                                        .child(icon(Icon::Square, 9.0, 0xf87171))
                                        .child("Stop"),
                                )
                            })
                            .child(
                                div()
                                    .id("term-clear-btn")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .hover(|s| s.bg(rgb(0x1b1e28)))
                                    .cursor_pointer()
                                    .text_size(px(10.5))
                                    .text_color(rgb(0x6b7280))
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                        this.terminal_entries.clear();
                                        cx.notify();
                                    }))
                                    .child("Clear"),
                            )
                            .child(div().px_1p5().py_0p5().rounded_sm().bg(rgb(0x141720)).text_size(px(10.0)).text_color(rgb(0x525866)).child(shortcut))
                            .child(
                                icon_btn("term-close-btn", 22.0)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.toggle_terminal(w, cx)))
                                    .child(icon(Icon::X, 12.5, 0x8b92a5)),
                            ),
                    ),
            )
            .child(
                div()
                    .id("terminal-output-scroll")
                    .track_scroll(&self.terminal_scroll)
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .px_3p5()
                    .py_2()
                    .child(rows),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_3p5()
                    .py_1p5()
                    .border_t_1()
                    .border_color(rgb(0x171a23))
                    .bg(rgb(0x0d1016))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .font_family("Menlo")
                    .child(div().flex_shrink_0().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0x34d399)).child("$"))
                    .child(div().flex_1().min_w_0().child(self.terminal_input.clone())),
            )
    }

    pub(super) fn render_right_side_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_tab = self.side_panel_tab;
        let spin_rad = (self.anim_epoch.elapsed().as_secs_f32() * 6.0) % std::f32::consts::TAU;
        let shortcut = format_keystroke_display(self.keybindings.binding(KeybindingAction::ToggleSidePanel));

        let tab_btn = |tab: SidePanelTab, label: &'static str, cx: &mut Context<Self>| {
            let sel = active_tab == tab;
            div()
                .id(SharedString::from(format!("side-panel-tab-{label}")))
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .bg(if sel { rgb(0x222634) } else { rgba(0x00000000) })
                .hover(move |s| s.bg(if sel { rgb(0x222634) } else { rgb(0x181b25) }))
                .text_xs()
                .font_weight(if sel { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                .text_color(if sel { rgb(0xf3f4f6) } else { rgb(0x8b92a5) })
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
            SidePanelTab::Changes => self.render_changes_tab(spin_rad, cx).into_any_element(),
            SidePanelTab::Activity => self.render_activity_tab().into_any_element(),
        };

        div()
            .w(px(340.0))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(0x0c0e13))
            .border_l_1()
            .border_color(rgb(0x1c1e26))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .px_3()
                    .border_b_1()
                    .border_color(rgb(0x1c1e26))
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
                            .child(tab_btn(SidePanelTab::Changes, "Changes", cx))
                            .child(tab_btn(SidePanelTab::Activity, "Activity", cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(div().px_1p5().py_0p5().rounded_sm().bg(rgb(0x141720)).text_size(px(10.0)).text_color(rgb(0x525866)).child(shortcut))
                            .child(
                                icon_btn("side-panel-close", 22.0)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.toggle_side_panel(cx)))
                                    .child(icon(Icon::X, 12.5, 0x8b92a5)),
                            ),
                    ),
            )
            .child(body)
    }

    fn render_changes_tab(&self, spin_rad: f32, cx: &mut Context<Self>) -> impl IntoElement {
        if self.effective_project_dir().is_none() {
            return div()
                .flex_1()
                .p_4()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(icon(Icon::FileDiff, 20.0, 0x525866))
                .child(div().text_xs().text_color(rgb(0x6b7280)).child("Attach a project to inspect Git changes."))
                .into_any_element();
        }

        let mut file_rows = div().flex().flex_col().gap_0p5();
        if self.git_changes.is_empty() && !self.loading_git_changes {
            file_rows = file_rows.child(
                div().px_2().py_3().text_xs().text_color(rgb(0x6b7280)).child("Working tree clean — no uncommitted changes."),
            );
        } else {
            for f in &self.git_changes {
                let sel = self.selected_diff_file.as_deref() == Some(f.path.as_str());
                let path = f.path.clone();
                let col = match f.status.as_str() {
                    "??" | "A" => 0x34d399,
                    "D" => 0xf87171,
                    _ => 0xfbbf24,
                };
                file_rows = file_rows.child(
                    div()
                        .id(SharedString::from(format!("diff-file-{}", f.path)))
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if sel { rgb(0x1e2433) } else { rgba(0x00000000) })
                        .hover(|s| s.bg(rgb(0x1a1e2b)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.load_git_file_diff(path.clone(), cx)))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .child(div().flex_shrink_0().w(px(18.0)).text_size(px(10.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(col)).child(f.status.clone()))
                                .child(div().min_w_0().truncate().text_xs().text_color(if sel { rgb(0xf3f4f6) } else { rgb(0xd1d5db) }).child(f.path.clone())),
                        )
                        .when(f.added > 0 || f.removed > 0, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .gap_1()
                                    .text_size(px(10.0))
                                    .when(f.added > 0, |e| e.child(div().text_color(rgb(0x34d399)).child(format!("+{}", f.added))))
                                    .when(f.removed > 0, |e| e.child(div().text_color(rgb(0xf87171)).child(format!("-{}", f.removed)))),
                            )
                        }),
                );
            }
        }

        let mut diff_col = div().w_full().min_w_0().flex().flex_col().font_family("Menlo");
        if self.loading_git_diff {
            diff_col = diff_col.child(div().p_2().text_xs().text_color(rgb(0x6b7280)).child("Loading diff..."));
        } else if self.selected_diff_file.is_some() {
            for line in self.selected_diff_text.lines().take(320) {
                let (bg, fg) = if line.starts_with("+++") || line.starts_with("---") {
                    (rgba(0x00000000), rgb(0x8b92a5))
                } else if line.starts_with('+') {
                    (rgba(0x10b9811e), rgb(0x6ee7b7))
                } else if line.starts_with('-') {
                    (rgba(0xef44441e), rgb(0xfca5a5))
                } else if line.starts_with("@@") {
                    (rgba(0x3b82f618), rgb(0x93c5fd))
                } else {
                    (rgba(0x00000000), rgb(0x9ca3af))
                };
                diff_col = diff_col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .py(px(0.5))
                        .bg(bg)
                        .text_size(px(10.5))
                        .text_color(fg)
                        .child(if line.is_empty() { " ".into() } else { line.to_string() }),
                );
            }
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
                    .border_color(rgb(0x1a1d27))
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
                            .child(icon(Icon::GitBranch, 12.5, 0x60a5fa))
                            .child(div().truncate().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xd1d5db)).child(self.git_branch.clone().unwrap_or_else(|| "git".into())))
                            .child(div().text_size(px(10.5)).text_color(rgb(0x6b7280)).child(format!("({})", self.git_changes.len()))),
                    )
                    .child(
                        icon_btn("side-panel-refresh-git", 22.0)
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.refresh_git_changes(cx)))
                            .child(if self.loading_git_changes {
                                icon_rotated(Icon::Loader, 12.0, 0x60a5fa, spin_rad)
                            } else {
                                icon(Icon::RefreshCw, 12.0, 0x8b92a5)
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
                    .border_color(rgb(0x1a1d27))
                    .child(file_rows),
            )
            .child(
                div()
                    .id("side-panel-diff-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .bg(rgb(0x0a0c11))
                    .py_2()
                    .child(diff_col),
            )
            .into_any_element()
    }

    fn render_activity_tab(&self) -> impl IntoElement {
        let mut rows = div().flex().flex_col().gap_1p5().p_3();
        let mut count = 0usize;
        for ev in &self.events {
            match ev {
                ThreadEvent::ToolInvoked { call, timestamp, .. } => {
                    count += 1;
                    rows = rows.child(
                        div()
                            .p_2p5()
                            .rounded_lg()
                            .bg(rgb(0x131620))
                            .border_1()
                            .border_color(rgb(0x202433))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0x93c5fd)).child(call.name.clone()))
                                    .child(div().text_size(px(10.0)).text_color(rgb(0x525866)).child(format_message_timestamp(*timestamp))),
                            )
                            .child(div().truncate().text_size(px(10.5)).text_color(rgb(0x8b92a5)).child(call.arguments_json.clone())),
                    );
                }
                ThreadEvent::ToolCompleted { result, .. } => {
                    count += 1;
                    let (bg, border, col, ic) = if result.is_error {
                        (0x241418, 0x4b1d24, 0xf87171, Icon::AlertTriangle)
                    } else {
                        (0x0f1219, 0x1c202d, 0x34d399, Icon::Check)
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
                                    .child(format!("{} {}", result.name, if result.is_error { "error" } else { "result" })),
                            )
                            .child(div().text_size(px(10.5)).text_color(rgb(0x6b7280)).child(take_chars(&result.output, 160))),
                    );
                }
                _ => {}
            }
        }
        if count == 0 {
            rows = rows.child(div().py_6().text_xs().text_color(rgb(0x6b7280)).child("No tool activity in this session yet."));
        }
        div()
            .id("side-panel-activity-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(rows)
    }

    pub(super) fn workspace_card_can_dock(&self) -> bool {
        let right_w = if self.side_panel_open { 340.0 } else { 0.0 };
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
                    for args in [&["diff", "--numstat"][..], &["diff", "--cached", "--numstat"][..]] {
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
                            let is_draft = v.get("isDraft").and_then(|b| b.as_bool()).unwrap_or(false);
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
            Command::new("open").args(["-a", app_name]).arg(&dir).spawn()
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

    pub(super) fn run_project_script(&mut self, cmd: String, w: &mut Window, cx: &mut Context<Self>) {
        self.workspace_card_popover_open = false;
        self.workspace_scripts_expanded = false;
        if !self.terminal_open {
            self.toggle_terminal(w, cx);
        }
        self.run_terminal_command(cmd, w, cx);
    }

    pub(super) fn trigger_commit_and_push(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.workspace_card_popover_open = false;
        if !self.terminal_open {
            self.toggle_terminal(w, cx);
        }
        if self.workspace_info.changed_files == 0 {
            self.run_terminal_command("git push".into(), w, cx);
        } else {
            self.terminal_input.update(cx, |i, cx| {
                i.set_text("git add -A && git commit -s -S -m \"\" && git push", w, cx);
            });
            w.focus(&self.terminal_input.focus_handle(cx), cx);
            cx.notify();
        }
    }

    pub(super) fn render_workspace_info_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let info = &self.workspace_info;
        let has_proj = self.effective_project_dir().is_some();
        let (editor_label, _) = info.current_editor();
        let multi_editors = info.editors.len() > 1;
        let branch_label = info
            .branch
            .clone()
            .or_else(|| self.git_branch.clone())
            .unwrap_or_else(|| if has_proj { "no git repo".into() } else { "No Project".into() });

        let mut card = div()
            .id("workspace-context-card")
            .occlude()
            .w(px(254.0))
            .p_2()
            .rounded_xl()
            .bg(rgb(0x13151b))
            .border_1()
            .border_color(rgba(0xffffff18))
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
                            .child(icon(Icon::Laptop, 13.5, 0x8b92a5))
                            .child(div().truncate().text_xs().text_color(rgb(0x9ca3af)).child(info.host_name.clone())),
                    )
                    .child(
                        icon_btn("ws-card-open-folder", 22.0)
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.open_project_in_finder(cx)))
                            .child(icon(Icon::Folder, 13.0, 0x8b92a5)),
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
                    .hover(|s| s.bg(rgb(0x1c1f2a)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.open_project_in_editor(cx)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .min_w_0()
                            .gap_2()
                            .child(icon(Icon::Code, 13.5, 0x38bdf8))
                            .child(div().truncate().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xe5e7eb)).child(format!("Open in {editor_label}"))),
                    )
                    .when(multi_editors, |el| {
                        el.child(
                            icon_btn("ws-card-cycle-editor", 20.0)
                                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.cycle_workspace_editor(cx);
                                }))
                                .child(icon(Icon::ChevronDown, 12.0, 0x6b7280)),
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
                    .hover(|s| s.bg(rgb(0x1c1f2a)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| {
                        if this.workspace_info.scripts.is_empty() {
                            this.workspace_card_popover_open = false;
                            if !this.terminal_open {
                                this.toggle_terminal(w, cx);
                            }
                        } else {
                            this.workspace_scripts_expanded = !this.workspace_scripts_expanded;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::Plus, 13.0, 0x8b92a5))
                            .child(div().text_xs().text_color(rgb(0xd1d5db)).child(if info.scripts.is_empty() {
                                "Run project script"
                            } else {
                                "Project scripts"
                            })),
                    )
                    .when(!info.scripts.is_empty(), |el| {
                        el.child(icon(
                            if self.workspace_scripts_expanded { Icon::ChevronDown } else { Icon::ChevronRight },
                            11.5,
                            0x6b7280,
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
                        .hover(|s| s.bg(rgb(0x1e2330)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| {
                            this.run_project_script(run_cmd.clone(), w, cx);
                        }))
                        .child(div().truncate().text_size(px(11.0)).text_color(rgb(0xd1d5db)).child(name.clone()))
                        .child(icon(Icon::Terminal, 11.0, 0x6b7280)),
                );
            }
            card = card.child(s_list);
        }

        if has_proj {
            card = card
                .child(divider())
                // Row 4: Git branch + refresh
                .child(
                    div()
                        .id("ws-card-branch")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x1c1f2a)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.refresh_workspace_info(cx)))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .min_w_0()
                                .gap_2()
                                .child(icon(Icon::GitBranch, 13.0, 0x8b92a5))
                                .child(div().truncate().text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(0xe5e7eb)).child(branch_label)),
                        )
                        .child(icon(Icon::RefreshCw, 11.0, 0x6b7280)),
                );

            // Row 5: Pull Request (when open PR exists for current branch)
            if let Some(pr) = &info.pr {
                let pr_url = pr.url.clone();
                let (badge_bg, badge_fg) = match pr.badge.as_str() {
                    "Draft" => (0x252834, 0x9ca3af),
                    "Merged" => (0x2a1f3d, 0xc4b5fd),
                    "Closed" => (0x3a1b20, 0xfca5a5),
                    _ => (0x1e2534, 0xd1d5db),
                };
                card = card.child(
                    div()
                        .id("ws-card-pr")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x1c1f2a)))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                            let _ = Command::new("open").arg(&pr_url).spawn();
                            this.workspace_card_popover_open = false;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap_2()
                                .child(div().pt_0p5().child(icon(Icon::GitPullRequest, 13.0, 0x9ca3af)))
                                .child(div().flex_1().min_w_0().truncate().text_xs().text_color(rgb(0xe5e7eb)).child(pr.title.clone())),
                        )
                        .child(
                            div()
                                .pl_5()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(div().text_size(px(11.0)).text_color(rgb(0x6b7280)).child(format!("#{}", pr.number)))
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
                        .hover(|s| s.bg(rgb(0x1c1f2a)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.trigger_commit_and_push(w, cx)))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(icon(Icon::GitCommit, 13.5, 0x8b92a5))
                                .child(div().text_xs().text_color(rgb(0xe5e7eb)).child("Commit & push")),
                        )
                        .child(icon(Icon::ChevronRight, 11.5, 0x6b7280)),
                )
                // Row 7: Changes (+N -M) -> opens Right Side Panel Changes tab
                .child(
                    div()
                        .id("ws-card-changes")
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x1c1f2a)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                            this.workspace_card_popover_open = false;
                            this.side_panel_tab = SidePanelTab::Changes;
                            if !this.side_panel_open {
                                this.toggle_side_panel(cx);
                            } else {
                                this.refresh_git_changes(cx);
                            }
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(icon(Icon::FileDiff, 13.0, 0x8b92a5))
                                .child(div().text_xs().text_color(rgb(0xe5e7eb)).child("Changes")),
                        )
                        .child(if info.added_lines > 0 || info.removed_lines > 0 {
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .child(div().text_color(rgb(0x34d399)).child(format!("+{}", info.added_lines)))
                                .child(div().text_color(rgb(0xf87171)).child(format!("-{}", info.removed_lines)))
                                .into_any_element()
                        } else {
                            div().text_size(px(11.0)).text_color(rgb(0x6b7280)).child("Clean").into_any_element()
                        }),
                );
        }

        card
    }
}

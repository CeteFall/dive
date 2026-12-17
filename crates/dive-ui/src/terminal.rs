use crate::appearance::ThemePalette;
use gpui::{
    App, Bounds, ClipboardItem, Context, FocusHandle, Focusable, Font, FontStyle, FontWeight, Hsla,
    KeyBinding, KeyDownEvent, MouseButton, ScrollDelta, ScrollEvent, SharedString, TextRun,
    UnderlineStyle, Window, actions, canvas, div, fill, point, prelude::*, px, rgb, rgba, size,
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCROLLBACK_LINES: usize = 2000;
const INITIAL_ROWS: u16 = 24;
const INITIAL_COLS: u16 = 80;

actions!(dive_terminal, [ClearTerminal, CopyTerminal, PasteTerminal]);

pub fn bind_terminal_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-k", ClearTerminal, Some("DiveTerminal")),
        KeyBinding::new("cmd-c", CopyTerminal, Some("DiveTerminal")),
        KeyBinding::new("cmd-v", PasteTerminal, Some("DiveTerminal")),
    ]);
}

pub struct TerminalView {
    focus_handle: FocusHandle,
    cwd: PathBuf,
    title: String,
    parser: Arc<Mutex<vt100::Parser>>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    child: Arc<Mutex<Option<Box<dyn portable_pty::Child + Send + Sync>>>>,
    dirty: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    size_cells: Arc<Mutex<(u16, u16)>>,
    palette: ThemePalette,
    font_family: SharedString,
    font_size_px: f32,
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        self.kill_process();
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    pub fn new(
        cwd: PathBuf,
        palette: ThemePalette,
        font_family: impl Into<SharedString>,
        font_size_px: f32,
        cx: &mut Context<Self>,
    ) -> Self {
        let rows = NonZeroU16::new(INITIAL_ROWS).unwrap();
        let cols = NonZeroU16::new(INITIAL_COLS).unwrap();
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let title = std::path::Path::new(&shell)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "shell".into());

        let mut view = Self {
            focus_handle: cx.focus_handle(),
            cwd,
            title,
            parser: Arc::new(Mutex::new(vt100::Parser::new(rows, cols, SCROLLBACK_LINES))),
            master: Arc::new(Mutex::new(None)),
            writer: Arc::new(Mutex::new(None)),
            child: Arc::new(Mutex::new(None)),
            dirty: Arc::new(AtomicBool::new(true)),
            exited: Arc::new(AtomicBool::new(false)),
            size_cells: Arc::new(Mutex::new((INITIAL_ROWS, INITIAL_COLS))),
            palette,
            font_family: font_family.into(),
            font_size_px,
        };
        view.spawn_shell();
        view.start_poll_loop(cx);
        view
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn cwd(&self) -> &PathBuf {
        &self.cwd
    }

    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    pub fn set_appearance(
        &mut self,
        palette: ThemePalette,
        font_family: impl Into<SharedString>,
        font_size_px: f32,
        cx: &mut Context<Self>,
    ) {
        self.palette = palette;
        self.font_family = font_family.into();
        self.font_size_px = font_size_px;
        cx.notify();
    }

    pub fn write_bytes(&self, data: &[u8]) {
        if let Ok(mut guard) = self.writer.lock()
            && let Some(writer) = guard.as_mut()
        {
            let _ = writer.write_all(data);
            let _ = writer.flush();
        }
        if let Ok(mut parser) = self.parser.lock()
            && parser.screen().scrollback() > 0
        {
            parser.screen_mut().set_scrollback(0);
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        // Reset screen & scrollback first, then send Ctrl+L so the shell redraws its prompt into the fresh screen.
        if let Ok(mut parser) = self.parser.lock() {
            let (rows, cols) = parser.screen().size();
            *parser = vt100::Parser::new(rows, cols, SCROLLBACK_LINES);
        }
        self.dirty.store(true, Ordering::Release);
        self.write_bytes(b"\x0c");
        cx.notify();
    }

    fn copy_screen(&self, cx: &mut Context<Self>) {
        if let Ok(parser) = self.parser.lock() {
            let contents = parser.screen().contents();
            cx.write_to_clipboard(ClipboardItem::new_string(contents));
        }
    }

    fn paste_clipboard(&self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard()
            && let Some(text) = item.text()
        {
            let bracketed = self
                .parser
                .lock()
                .map(|p| p.screen().bracketed_paste())
                .unwrap_or(false);
            if bracketed {
                let mut payload = Vec::with_capacity(text.len() + 12);
                payload.extend_from_slice(b"\x1b[200~");
                payload.extend_from_slice(text.as_bytes());
                payload.extend_from_slice(b"\x1b[201~");
                self.write_bytes(&payload);
            } else {
                self.write_bytes(text.as_bytes());
            }
        }
    }

    pub fn restart(&mut self, cwd: Option<PathBuf>, cx: &mut Context<Self>) {
        if let Some(dir) = cwd.filter(|d| d.is_dir()) {
            self.cwd = dir;
        }
        self.kill_process();
        if let Ok(mut parser) = self.parser.lock() {
            let (rows, cols) = parser.screen().size();
            *parser = vt100::Parser::new(rows, cols, SCROLLBACK_LINES);
        }
        self.exited.store(false, Ordering::Relaxed);
        self.spawn_shell();
        self.dirty.store(true, Ordering::Release);
        cx.notify();
    }

    fn kill_process(&self) {
        if let Ok(mut child) = self.child.lock()
            && let Some(mut c) = child.take()
        {
            let _ = c.kill();
        }
        if let Ok(mut w) = self.writer.lock() {
            *w = None;
        }
        if let Ok(mut m) = self.master.lock() {
            *m = None;
        }
    }

    fn spawn_shell(&mut self) {
        let (rows, cols) = *self.size_cells.lock().unwrap();
        let pty_system = native_pty_system();
        let pair = match pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            Ok(p) => p,
            Err(err) => {
                if let Ok(mut parser) = self.parser.lock() {
                    parser.process(format!("Failed to open PTY: {err}\r\n").as_bytes());
                }
                self.exited.store(true, Ordering::Relaxed);
                return;
            }
        };

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let mut cmd = CommandBuilder::new(&shell);
        cmd.arg("-l");
        if self.cwd.is_dir() {
            cmd.cwd(&self.cwd);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        if std::env::var("LANG").is_err() {
            cmd.env("LANG", "en_US.UTF-8");
        }

        let child = match pair.slave.spawn_command(cmd) {
            Ok(c) => c,
            Err(err) => {
                if let Ok(mut parser) = self.parser.lock() {
                    parser.process(format!("Failed to spawn {shell}: {err}\r\n").as_bytes());
                }
                self.exited.store(true, Ordering::Relaxed);
                return;
            }
        };
        drop(pair.slave);

        let reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(err) => {
                if let Ok(mut parser) = self.parser.lock() {
                    parser.process(format!("Failed to attach PTY reader: {err}\r\n").as_bytes());
                }
                self.exited.store(true, Ordering::Relaxed);
                return;
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(err) => {
                if let Ok(mut parser) = self.parser.lock() {
                    parser.process(format!("Failed to attach PTY writer: {err}\r\n").as_bytes());
                }
                self.exited.store(true, Ordering::Relaxed);
                return;
            }
        };

        *self.child.lock().unwrap() = Some(child);
        *self.writer.lock().unwrap() = Some(writer);
        *self.master.lock().unwrap() = Some(pair.master);

        let parser = self.parser.clone();
        let dirty = self.dirty.clone();
        let exited = self.exited.clone();
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut p) = parser.lock() {
                            p.process(&buf[..n]);
                        }
                        dirty.store(true, Ordering::Release);
                    }
                    Err(_) => break,
                }
            }
            if let Ok(mut p) = parser.lock() {
                p.process(b"\r\n\x1b[90m[process exited]\x1b[0m\r\n");
            }
            exited.store(true, Ordering::Relaxed);
            dirty.store(true, Ordering::Release);
        });
    }

    fn start_poll_loop(&self, cx: &mut Context<Self>) {
        let dirty = self.dirty.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(24))
                    .await;
                if dirty.swap(false, Ordering::AcqRel) {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                } else if this.upgrade().is_none() {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let key = ks.key.as_str();

        // Let app-level Cmd shortcuts pass through cleanly.
        if ks.modifiers.platform && !ks.modifiers.control && !ks.modifiers.alt {
            match key {
                "v" => {
                    cx.stop_propagation();
                    self.paste_clipboard(cx);
                    return;
                }
                "c" => {
                    cx.stop_propagation();
                    self.copy_screen(cx);
                    return;
                }
                "k" => {
                    cx.stop_propagation();
                    self.clear(cx);
                    return;
                }
                _ => return,
            }
        }

        let app_cursor = self
            .parser
            .lock()
            .map(|p| p.screen().application_cursor())
            .unwrap_or(false);

        let bytes: Option<Vec<u8>> = if ks.modifiers.control && !ks.modifiers.platform {
            ctrl_key_bytes(key)
        } else {
            special_key_bytes(key, ks.modifiers.shift, app_cursor).or_else(|| {
                if let Some(ch) = ks.key_char.as_deref().filter(|s| !s.is_empty()) {
                    if ks.modifiers.alt && ch.len() == 1 && ch.is_ascii() {
                        let mut v = vec![0x1b];
                        v.extend_from_slice(ch.as_bytes());
                        Some(v)
                    } else {
                        Some(ch.as_bytes().to_vec())
                    }
                } else if key.len() == 1 && !ks.modifiers.platform {
                    let b = key.as_bytes()[0];
                    if ks.modifiers.alt {
                        Some(vec![0x1b, b])
                    } else {
                        Some(vec![b])
                    }
                } else {
                    None
                }
            })
        };

        if let Some(data) = bytes {
            cx.stop_propagation();
            self.write_bytes(&data);
        }
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let delta_lines = match ev.delta {
            ScrollDelta::Lines(pt) => pt.y.round() as i32,
            ScrollDelta::Pixels(pt) => {
                let py: f32 = pt.y.into();
                (py / 18.0).round() as i32
            }
        };
        if delta_lines == 0 {
            return;
        }
        let Ok(mut parser) = self.parser.lock() else {
            return;
        };
        if parser.screen().alternate_screen() {
            let seq = if delta_lines > 0 {
                b"\x1b[A"
            } else {
                b"\x1b[B"
            };
            drop(parser);
            for _ in 0..delta_lines.unsigned_abs().min(5) {
                self.write_bytes(seq);
            }
            return;
        }
        let cur = parser.screen().scrollback();
        let next = if delta_lines > 0 {
            cur.saturating_add(delta_lines as usize)
        } else {
            cur.saturating_sub((-delta_lines) as usize)
        };
        parser.screen_mut().set_scrollback(next);
        cx.notify();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let font_family = self.font_family.clone();
        let font_size = px(self.font_size_px);
        let is_focused = self.focus_handle.is_focused(window);
        let parser_pre = self.parser.clone();
        let parser_paint = self.parser.clone();
        let master = self.master.clone();
        let size_cells = self.size_cells.clone();

        div()
            .id("pty-terminal-surface")
            .key_context("DiveTerminal")
            .size_full()
            .bg(rgb(palette.terminal_bg))
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ClearTerminal, _, cx| {
                this.clear(cx);
            }))
            .on_action(cx.listener(|this, _: &CopyTerminal, _, cx| {
                this.copy_screen(cx);
            }))
            .on_action(cx.listener(|this, _: &PasteTerminal, _, cx| {
                this.paste_clipboard(cx);
            }))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    w.focus(&this.focus_handle, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll(cx.listener(Self::on_scroll))
            .px_2p5()
            .py_1p5()
            .child(
                canvas(
                    move |bounds, window, _cx| {
                        let base_font = Font {
                            family: font_family.clone(),
                            features: Default::default(),
                            fallbacks: None,
                            weight: FontWeight::NORMAL,
                            style: FontStyle::Normal,
                        };
                        let probe = window.text_system().shape_line(
                            SharedString::from("M"),
                            font_size,
                            &[TextRun {
                                len: 1,
                                font: base_font.clone(),
                                color: rgb(palette.terminal_fg).into(),
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            }],
                            None,
                        );
                        let cell_w: f32 = f32::from(probe.width).max(f32::from(font_size) * 0.55);
                        let line_h: f32 = (f32::from(font_size) * 1.38).ceil().max(12.0);
                        let bw: f32 = bounds.size.width.into();
                        let bh: f32 = bounds.size.height.into();
                        let cols = ((bw / cell_w).floor() as u16).max(20);
                        let rows = ((bh / line_h).floor() as u16).max(4);

                        let mut sz = size_cells.lock().unwrap();
                        if *sz != (rows, cols) {
                            *sz = (rows, cols);
                            if let (Some(nr), Some(nc)) =
                                (NonZeroU16::new(rows), NonZeroU16::new(cols))
                                && let Ok(mut p) = parser_pre.lock()
                            {
                                p.screen_mut().set_size(nr, nc);
                            }
                            if let Ok(m) = master.lock()
                                && let Some(pty) = m.as_ref()
                            {
                                let _ = pty.resize(PtySize {
                                    rows,
                                    cols,
                                    pixel_width: bw as u16,
                                    pixel_height: bh as u16,
                                });
                            }
                        }
                        (base_font, cell_w, line_h, rows, cols)
                    },
                    move |bounds, (base_font, cell_w, line_h, rows, cols), window, cx| {
                        window.paint_quad(fill(bounds, rgb(palette.terminal_bg)));

                        let Ok(parser) = parser_paint.lock() else {
                            return;
                        };
                        let screen = parser.screen();
                        let scrollback = screen.scrollback();
                        let (cur_row, cur_col) = screen.cursor_position();
                        let show_cursor = !screen.hide_cursor() && scrollback == 0;

                        for r in 0..rows {
                            let y = bounds.top() + px(r as f32 * line_h);
                            let mut row_text = String::with_capacity(cols as usize);
                            let mut runs: Vec<TextRun> = Vec::new();
                            let mut bg_spans: Vec<(u16, u16, u32)> = Vec::new();

                            let mut c = 0u16;
                            while c < cols {
                                let Some(cell) = screen.cell(r, c) else {
                                    c += 1;
                                    continue;
                                };
                                if cell.is_wide_continuation() {
                                    c += 1;
                                    continue;
                                }
                                let is_wide = cell.is_wide();
                                let col_span = if is_wide { 2 } else { 1 };
                                let raw_fg = resolve_vt_color(
                                    cell.fgcolor(),
                                    palette.terminal_fg,
                                    &palette.terminal_ansi,
                                );
                                let raw_bg = resolve_vt_color(
                                    cell.bgcolor(),
                                    palette.terminal_bg,
                                    &palette.terminal_ansi,
                                );
                                let (fg, bg) = if cell.inverse() {
                                    (raw_bg, raw_fg)
                                } else {
                                    (raw_fg, raw_bg)
                                };

                                if bg != palette.terminal_bg {
                                    if let Some(last) = bg_spans.last_mut() {
                                        if last.1 == c && last.2 == bg {
                                            last.1 = c + col_span;
                                        } else {
                                            bg_spans.push((c, c + col_span, bg));
                                        }
                                    } else {
                                        bg_spans.push((c, c + col_span, bg));
                                    }
                                }

                                let text_slice = cell.contents();
                                let ch_str = if text_slice.is_empty() {
                                    " "
                                } else {
                                    text_slice
                                };
                                let byte_len = ch_str.len();
                                row_text.push_str(ch_str);

                                let weight = if cell.bold() {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::NORMAL
                                };
                                let style = if cell.italic() {
                                    FontStyle::Italic
                                } else {
                                    FontStyle::Normal
                                };
                                let fg_hsla: Hsla = rgb(fg).into();
                                let underline = cell.underline().then_some(UnderlineStyle {
                                    color: Some(fg_hsla),
                                    thickness: px(1.0),
                                    wavy: false,
                                });

                                if let Some(prev) = runs.last_mut() {
                                    if prev.color == fg_hsla
                                        && prev.font.weight == weight
                                        && prev.font.style == style
                                        && prev.underline.is_some() == underline.is_some()
                                    {
                                        prev.len += byte_len;
                                    } else {
                                        runs.push(TextRun {
                                            len: byte_len,
                                            font: Font {
                                                weight,
                                                style,
                                                ..base_font.clone()
                                            },
                                            color: fg_hsla,
                                            background_color: None,
                                            underline,
                                            strikethrough: None,
                                        });
                                    }
                                } else {
                                    runs.push(TextRun {
                                        len: byte_len,
                                        font: Font {
                                            weight,
                                            style,
                                            ..base_font.clone()
                                        },
                                        color: fg_hsla,
                                        background_color: None,
                                        underline,
                                        strikethrough: None,
                                    });
                                }
                                c += col_span;
                            }

                            for (start_c, end_c, bg_rgb) in bg_spans {
                                let rect = Bounds::new(
                                    point(bounds.left() + px(start_c as f32 * cell_w), y),
                                    size(px((end_c - start_c) as f32 * cell_w), px(line_h)),
                                );
                                window.paint_quad(fill(rect, rgb(bg_rgb)));
                            }

                            if !row_text.trim_end().is_empty() {
                                let shaped = window.text_system().shape_line(
                                    SharedString::from(row_text),
                                    font_size,
                                    &runs,
                                    None,
                                );
                                let _ = shaped.paint(
                                    point(bounds.left(), y),
                                    px(line_h),
                                    gpui::TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        }

                        if show_cursor && cur_row < rows && cur_col < cols {
                            let cx_pos = bounds.left() + px(cur_col as f32 * cell_w);
                            let cy_pos = bounds.top() + px(cur_row as f32 * line_h);
                            let cursor_bounds = Bounds::new(
                                point(cx_pos, cy_pos + px(1.0)),
                                size(
                                    px(if is_focused { cell_w.max(2.0) } else { 2.0 }),
                                    px(line_h - 2.0),
                                ),
                            );
                            let cursor_col = if is_focused {
                                rgba((palette.terminal_cursor << 8) | 0xaa)
                            } else {
                                rgba((palette.terminal_cursor << 8) | 0x55)
                            };
                            window.paint_quad(fill(cursor_bounds, cursor_col));
                        }
                    },
                )
                .size_full(),
            )
    }
}

fn ctrl_key_bytes(key: &str) -> Option<Vec<u8>> {
    let b = key.as_bytes();
    if b.len() == 1 {
        let lower = b[0].to_ascii_lowercase();
        if lower.is_ascii_lowercase() {
            return Some(vec![lower - b'a' + 1]);
        }
        return match b[0] {
            b'@' | b' ' => Some(vec![0x00]),
            b'[' => Some(vec![0x1b]),
            b'\\' => Some(vec![0x1c]),
            b']' => Some(vec![0x1d]),
            b'^' => Some(vec![0x1e]),
            b'_' => Some(vec![0x1f]),
            _ => None,
        };
    }
    None
}

fn special_key_bytes(key: &str, shift: bool, app_cursor: bool) -> Option<Vec<u8>> {
    let bytes: &[u8] = match key {
        "enter" => b"\r",
        "backspace" => b"\x7f",
        "tab" => {
            if shift {
                b"\x1b[Z"
            } else {
                b"\t"
            }
        }
        "escape" => b"\x1b",
        "up" => {
            if app_cursor {
                b"\x1bOA"
            } else {
                b"\x1b[A"
            }
        }
        "down" => {
            if app_cursor {
                b"\x1bOB"
            } else {
                b"\x1b[B"
            }
        }
        "right" => {
            if app_cursor {
                b"\x1bOC"
            } else {
                b"\x1b[C"
            }
        }
        "left" => {
            if app_cursor {
                b"\x1bOD"
            } else {
                b"\x1b[D"
            }
        }
        "home" => {
            if app_cursor {
                b"\x1bOH"
            } else {
                b"\x1b[H"
            }
        }
        "end" => {
            if app_cursor {
                b"\x1bOF"
            } else {
                b"\x1b[F"
            }
        }
        "delete" => b"\x1b[3~",
        "pageup" => b"\x1b[5~",
        "pagedown" => b"\x1b[6~",
        "f1" => b"\x1bOP",
        "f2" => b"\x1bOQ",
        "f3" => b"\x1bOR",
        "f4" => b"\x1bOS",
        "f5" => b"\x1b[15~",
        "f6" => b"\x1b[17~",
        "f7" => b"\x1b[18~",
        "f8" => b"\x1b[19~",
        "f9" => b"\x1b[20~",
        "f10" => b"\x1b[21~",
        "f11" => b"\x1b[23~",
        "f12" => b"\x1b[24~",
        _ => return None,
    };
    Some(bytes.to_vec())
}

fn resolve_vt_color(color: vt100::Color, default_rgb: u32, ansi: &[u32; 16]) -> u32 {
    match color {
        vt100::Color::Default => default_rgb,
        vt100::Color::Idx(i) if i < 16 => ansi[i as usize],
        vt100::Color::Idx(i) if i < 232 => {
            let idx = i - 16;
            let r = idx / 36;
            let g = (idx % 36) / 6;
            let b = idx % 6;
            let to_u8 = |v: u8| if v == 0 { 0u32 } else { 55 + v as u32 * 40 };
            (to_u8(r) << 16) | (to_u8(g) << 8) | to_u8(b)
        }
        vt100::Color::Idx(i) => {
            let v = 8 + (i - 232) as u32 * 10;
            (v << 16) | (v << 8) | v
        }
        vt100::Color::Rgb(r, g, b) => ((r as u32) << 16) | ((g as u32) << 8) | (b as u32),
    }
}

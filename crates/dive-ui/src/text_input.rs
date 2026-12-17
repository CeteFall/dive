use crate::appearance::ThemePalette;
use gpui::{
    App, AvailableSpace, Bounds, ClipboardEntry, ClipboardItem, ContentMask, Context, Corners,
    CursorStyle, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, FontWeight, GlobalElementId, Image, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollDelta,
    ScrollEvent, ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window,
    WrappedLine, actions, div, fill, point, prelude::*, px, relative, rgb, rgba, size,
};
use std::ops::Range;
use std::path::{Path, PathBuf};
use unicode_segmentation::UnicodeSegmentation;

actions!(
    dive_input,
    [
        Backspace,
        Delete,
        DeleteWordBackward,
        DeleteToBeginningOfLine,
        DeleteToEndOfLine,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        SelectToBeginningOfLine,
        SelectToEndOfLine,
        SelectAll,
        Home,
        End,
        Undo,
        Redo,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Submit,
        InsertNewline,
        SelectUp,
        SelectDown,
        NavUp,
        NavDown,
        NavTab,
    ]
);

pub fn bind_input_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("DiveTextInput")),
        KeyBinding::new("delete", Delete, Some("DiveTextInput")),
        KeyBinding::new("alt-backspace", DeleteWordBackward, Some("DiveTextInput")),
        KeyBinding::new("ctrl-w", DeleteWordBackward, Some("DiveTextInput")),
        KeyBinding::new(
            "cmd-backspace",
            DeleteToBeginningOfLine,
            Some("DiveTextInput"),
        ),
        KeyBinding::new("ctrl-u", DeleteToBeginningOfLine, Some("DiveTextInput")),
        KeyBinding::new("ctrl-k", DeleteToEndOfLine, Some("DiveTextInput")),
        KeyBinding::new("left", Left, Some("DiveTextInput")),
        KeyBinding::new("right", Right, Some("DiveTextInput")),
        KeyBinding::new("alt-left", WordLeft, Some("DiveTextInput")),
        KeyBinding::new("alt-right", WordRight, Some("DiveTextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("DiveTextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("DiveTextInput")),
        KeyBinding::new("alt-shift-left", SelectWordLeft, Some("DiveTextInput")),
        KeyBinding::new("alt-shift-right", SelectWordRight, Some("DiveTextInput")),
        KeyBinding::new(
            "cmd-shift-left",
            SelectToBeginningOfLine,
            Some("DiveTextInput"),
        ),
        KeyBinding::new("cmd-shift-right", SelectToEndOfLine, Some("DiveTextInput")),
        KeyBinding::new("cmd-a", SelectAll, Some("DiveTextInput")),
        KeyBinding::new("cmd-v", Paste, Some("DiveTextInput")),
        KeyBinding::new("cmd-c", Copy, Some("DiveTextInput")),
        KeyBinding::new("cmd-x", Cut, Some("DiveTextInput")),
        KeyBinding::new("cmd-z", Undo, Some("DiveTextInput")),
        KeyBinding::new("cmd-shift-z", Redo, Some("DiveTextInput")),
        KeyBinding::new("home", Home, Some("DiveTextInput")),
        KeyBinding::new("end", End, Some("DiveTextInput")),
        KeyBinding::new("cmd-left", Home, Some("DiveTextInput")),
        KeyBinding::new("cmd-right", End, Some("DiveTextInput")),
        KeyBinding::new("ctrl-a", Home, Some("DiveTextInput")),
        KeyBinding::new("ctrl-e", End, Some("DiveTextInput")),
        KeyBinding::new("enter", Submit, Some("DiveTextInput")),
        KeyBinding::new("cmd-enter", Submit, Some("DiveTextInput")),
        KeyBinding::new("shift-enter", InsertNewline, Some("DiveTextInput")),
        KeyBinding::new("alt-enter", InsertNewline, Some("DiveTextInput")),
        KeyBinding::new("up", NavUp, Some("DiveTextInput")),
        KeyBinding::new("down", NavDown, Some("DiveTextInput")),
        KeyBinding::new("shift-up", SelectUp, Some("DiveTextInput")),
        KeyBinding::new("shift-down", SelectDown, Some("DiveTextInput")),
        KeyBinding::new("tab", NavTab, Some("DiveTextInput")),
        KeyBinding::new(
            "ctrl-cmd-space",
            ShowCharacterPalette,
            Some("DiveTextInput"),
        ),
    ]);
}

#[derive(Debug, Clone)]
pub struct InputSubmitEvent {
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct InputChangedEvent {
    pub text: String,
    pub cursor: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputNavKey {
    Up,
    Down,
    Tab,
}

#[derive(Debug, Clone, Copy)]
pub struct InputNavEvent {
    pub key: InputNavKey,
}

#[derive(Debug, Clone)]
pub struct InputPasteImageEvent {
    pub images: Vec<Image>,
    pub paths: Vec<PathBuf>,
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff"
            )
        })
        .unwrap_or(false)
}

/// Horizontal spacer reserved at the start of an inline mention for its rounded monogram badge.
pub const INLINE_BADGE_SPACER: &str = "\u{2003}\u{2002}";

/// Atomic inline mention displayed directly inside [`TextInput`] (e.g. `[DE] Session Title`)
/// while serializing back to `raw_token` (`@session:<id>`) on submit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineMention {
    pub range: Range<usize>,
    pub raw_token: String,
    pub badge_text: String,
    pub badge_bg: u32,
    pub badge_fg: u32,
    pub text_color: u32,
}

/// Paints a crisp compact rounded monogram badge (e.g. `[DE]`) aligned with a text line.
#[allow(clippy::too_many_arguments)]
pub fn paint_inline_monogram_badge(
    origin_x: Pixels,
    line_top: Pixels,
    line_height: Pixels,
    badge_text: &str,
    badge_bg: u32,
    badge_fg: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let badge_w = px(18.0);
    let badge_h = px(16.0);
    let badge_y = line_top + (line_height - badge_h) / 2.0;
    let badge_bounds = Bounds {
        origin: point(origin_x, badge_y),
        size: size(badge_w, badge_h),
    };
    let mut quad = fill(badge_bounds, rgb(badge_bg));
    quad.corner_radii = Corners::all(px(4.0));
    window.paint_quad(quad);

    let mut font = window.text_style().font();
    font.weight = FontWeight::BOLD;
    let shaped = window.text_system().shape_line(
        SharedString::from(badge_text.to_string()),
        px(9.0),
        &[TextRun {
            len: badge_text.len(),
            font,
            color: rgb(badge_fg).into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
        None,
    );
    let glyph_h = px(11.0);
    let tx = badge_bounds.left() + (badge_w - shaped.width) / 2.0;
    let ty = badge_bounds.top() + (badge_h - glyph_h) / 2.0;
    let _ = shaped.paint(
        point(tx, ty),
        glyph_h,
        gpui::TextAlign::Left,
        None,
        window,
        cx,
    );
}

#[derive(Debug, Clone)]
struct EditSnapshot {
    content: SharedString,
    selected_range: Range<usize>,
    inline_mentions: Vec<InlineMention>,
}

struct ShapedParagraph {
    byte_start: usize,
    byte_end: usize,
    line: WrappedLine,
    y_offset: Pixels,
    height: Pixels,
}

struct MultilineLayout {
    paragraphs: Vec<ShapedParagraph>,
    line_height: Pixels,
    total_height: Pixels,
    content_text: SharedString,
}

impl MultilineLayout {
    fn position_for_index(&self, index: usize) -> Point<Pixels> {
        let Some(last) = self.paragraphs.last() else {
            return point(px(0.), px(0.));
        };
        let para = self
            .paragraphs
            .iter()
            .find(|p| index >= p.byte_start && index <= p.byte_end)
            .unwrap_or(last);
        let local = index
            .saturating_sub(para.byte_start)
            .min(para.line.text.len());
        let pt = para
            .line
            .position_for_index(local, self.line_height)
            .unwrap_or_else(|| point(px(0.), px(0.)));
        point(pt.x, para.y_offset + pt.y)
    }

    fn closest_index_for_position(&self, content_pos: Point<Pixels>) -> usize {
        let Some(last) = self.paragraphs.last() else {
            return 0;
        };
        if content_pos.y < px(0.) {
            return 0;
        }
        let para = self
            .paragraphs
            .iter()
            .find(|p| content_pos.y >= p.y_offset && content_pos.y < p.y_offset + p.height)
            .unwrap_or(last);
        let local_y =
            (content_pos.y - para.y_offset).clamp(px(0.), (para.height - px(1.)).max(px(0.)));
        let local_x = content_pos.x.max(px(0.));
        let local_idx = match para
            .line
            .closest_index_for_position(point(local_x, local_y), self.line_height)
        {
            Ok(i) | Err(i) => i,
        };
        (para.byte_start + local_idx).min(self.content_text.len())
    }

    fn selection_quads(
        &self,
        range: &Range<usize>,
        bounds: Bounds<Pixels>,
        scroll_y: Pixels,
        color: gpui::Rgba,
    ) -> Vec<PaintQuad> {
        let mut quads = Vec::new();
        if range.is_empty() {
            return quads;
        }
        for para in &self.paragraphs {
            if para.byte_end < range.start || para.byte_start > range.end {
                continue;
            }
            let sel_s = range
                .start
                .saturating_sub(para.byte_start)
                .min(para.line.text.len());
            let sel_e = range
                .end
                .saturating_sub(para.byte_start)
                .min(para.line.text.len());
            let includes_newline = range.end > para.byte_end;

            // Collect visual sub-line byte ranges within this wrapped paragraph.
            let mut sub_starts = vec![0usize];
            for wb in para.line.wrap_boundaries() {
                if let Some(run) = para.line.runs().get(wb.run_ix)
                    && let Some(glyph) = run.glyphs.get(wb.glyph_ix)
                {
                    sub_starts.push(glyph.index);
                }
            }
            let num_subs = sub_starts.len();
            for (sub_ix, &sub_start) in sub_starts.iter().enumerate() {
                let sub_end = sub_starts
                    .get(sub_ix + 1)
                    .copied()
                    .unwrap_or(para.line.text.len());
                let is_last_sub = sub_ix + 1 == num_subs;
                let s = sel_s.max(sub_start).min(sub_end);
                let e = sel_e.max(sub_start).min(sub_end);
                let extends_newline = is_last_sub && includes_newline && sel_e >= sub_start;
                if s >= e && !extends_newline {
                    continue;
                }
                let start_x = if s == sub_start {
                    px(0.)
                } else {
                    para.line
                        .position_for_index(s, self.line_height)
                        .map(|p| p.x)
                        .unwrap_or(px(0.))
                };
                let mut end_x = if e == sub_start {
                    px(0.)
                } else if e == sub_end && !is_last_sub {
                    // For a wrapped sub-line end, measure from unwrapped layout width up to sub_end.
                    let base_x = para.line.unwrapped_layout.x_for_index(sub_start);
                    (para.line.unwrapped_layout.x_for_index(sub_end) - base_x).max(px(0.))
                } else {
                    para.line
                        .position_for_index(e, self.line_height)
                        .map(|p| p.x)
                        .unwrap_or(px(0.))
                };
                if extends_newline {
                    end_x = (end_x + px(6.)).min(bounds.size.width);
                }
                if end_x <= start_x {
                    continue;
                }
                let top =
                    bounds.top() + para.y_offset + self.line_height * sub_ix as f32 - scroll_y;
                let bottom = top + self.line_height;
                if bottom <= bounds.top() || top >= bounds.bottom() {
                    continue;
                }
                quads.push(fill(
                    Bounds::from_corners(
                        point(bounds.left() + start_x, top),
                        point(bounds.left() + end_x.min(bounds.size.width), bottom),
                    ),
                    color,
                ));
            }
        }
        quads
    }
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    inline_mentions: Vec<InlineMention>,
    placeholder: SharedString,
    borderless: bool,
    compact: bool,
    max_lines: Option<usize>,
    allow_empty_submit: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_multiline_layout: Option<MultilineLayout>,
    last_bounds: Option<Bounds<Pixels>>,
    last_scroll_x: Pixels,
    scroll_y: Pixels,
    needs_scroll_to_caret: bool,
    preferred_x: Option<Pixels>,
    is_selecting: bool,
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
    text_color_rgb: u32,
    placeholder_color_rgb: u32,
    bg_color_rgb: u32,
    border_color_rgb: u32,
    focus_color_rgb: u32,
}

impl EventEmitter<InputSubmitEvent> for TextInput {}
impl EventEmitter<InputChangedEvent> for TextInput {}
impl EventEmitter<InputNavEvent> for TextInput {}
impl EventEmitter<InputPasteImageEvent> for TextInput {}

impl TextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            inline_mentions: Vec::new(),
            placeholder: placeholder.into(),
            borderless: false,
            compact: false,
            max_lines: None,
            allow_empty_submit: false,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_multiline_layout: None,
            last_bounds: None,
            last_scroll_x: px(0.),
            scroll_y: px(0.),
            needs_scroll_to_caret: false,
            preferred_x: None,
            is_selecting: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            text_color_rgb: 0xf3f4f6,
            placeholder_color_rgb: 0x6b7280,
            bg_color_rgb: 0x13151c,
            border_color_rgb: 0x262936,
            focus_color_rgb: 0x38bdf8,
        }
    }

    pub fn apply_theme(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.text_color_rgb = palette.text;
        self.placeholder_color_rgb = palette.text_muted;
        self.bg_color_rgb = palette.input_bg;
        self.border_color_rgb = palette.border;
        self.focus_color_rgb = palette.accent;
        cx.notify();
    }

    pub fn borderless(mut self) -> Self {
        self.borderless = true;
        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn allow_empty_submit(mut self) -> Self {
        self.allow_empty_submit = true;
        self
    }

    /// Enable wrapped multiline editing with auto-expanding height up to `max_lines`
    /// (falling back to internal vertical scrolling beyond `max_lines`).
    pub fn multiline(mut self, max_lines: usize) -> Self {
        self.max_lines = Some(max_lines.max(1));
        self
    }

    pub fn is_multiline(&self) -> bool {
        self.max_lines.is_some()
    }

    pub fn text(&self) -> String {
        self.content.to_string()
    }

    pub fn rendered_height_px(&self) -> f32 {
        self.last_bounds
            .map(|b| f32::from(b.size.height))
            .unwrap_or(22.0)
    }

    /// Returns the wire-ready text with every inline mention substituted back to its raw token
    /// (e.g. `@session:df41f16e`).
    pub fn resolved_text(&self) -> String {
        if self.inline_mentions.is_empty() {
            return self.content.to_string();
        }
        let s = self.content.as_ref();
        let mut sorted = self.inline_mentions.clone();
        sorted.sort_by_key(|m| m.range.start);
        let mut out = String::with_capacity(s.len());
        let mut pos = 0usize;
        for m in sorted {
            if m.range.start >= pos && m.range.end <= s.len() {
                out.push_str(&s[pos..m.range.start]);
                out.push_str(&m.raw_token);
                pos = m.range.end;
            }
        }
        if pos < s.len() {
            out.push_str(&s[pos..]);
        }
        out
    }

    /// Replaces `[token_start..cursor]` with an atomic inline mention (`[DE] Session Title `)
    /// right where the user typed `@...`.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_inline_mention(
        &mut self,
        token_start: usize,
        raw_token: String,
        label: &str,
        badge_text: String,
        badge_bg: u32,
        badge_fg: u32,
        text_color: u32,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let start = token_start.min(self.content.len());
        let end = self.cursor_offset().max(start).min(self.content.len());
        let display_token = format!("{INLINE_BADGE_SPACER}{label}");
        let inserted = format!("{display_token} ");

        self.push_undo();
        self.adjust_mentions_for_edit(start..end, inserted.len());
        let mut next = String::with_capacity(self.content.len() + inserted.len());
        next.push_str(&self.content[..start]);
        next.push_str(&inserted);
        next.push_str(&self.content[end..]);
        self.content = next.into();

        self.inline_mentions.push(InlineMention {
            range: start..(start + display_token.len()),
            raw_token,
            badge_text,
            badge_bg,
            badge_fg,
            text_color,
        });
        self.inline_mentions.sort_by_key(|m| m.range.start);

        let caret = start + inserted.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(InputChangedEvent {
            text: self.content.to_string(),
            cursor: self.cursor_offset(),
        });
        cx.notify();
    }

    fn adjust_mentions_for_edit(&mut self, replaced: Range<usize>, inserted_len: usize) {
        let delta = inserted_len as isize - (replaced.end as isize - replaced.start as isize);
        self.inline_mentions.retain_mut(|m| {
            if m.range.end <= replaced.start {
                return true;
            }
            if m.range.start >= replaced.end {
                m.range.start = (m.range.start as isize + delta).max(0) as usize;
                m.range.end = (m.range.end as isize + delta).max(0) as usize;
                return true;
            }
            false
        });
    }

    /// Replaces `[start..cursor]` with plain text while keeping existing inline mentions intact.
    pub fn replace_from(
        &mut self,
        start: usize,
        replacement: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let s = start.min(self.content.len());
        let e = self.cursor_offset().max(s).min(self.content.len());
        self.push_undo();
        self.adjust_mentions_for_edit(s..e, replacement.len());
        let mut next = String::with_capacity(self.content.len() + replacement.len());
        next.push_str(&self.content[..s]);
        next.push_str(replacement);
        next.push_str(&self.content[e..]);
        self.content = next.into();
        let caret = s + replacement.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(InputChangedEvent {
            text: self.content.to_string(),
            cursor: self.cursor_offset(),
        });
        cx.notify();
    }

    pub fn set_text(
        &mut self,
        text: impl Into<SharedString>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let s: SharedString = text.into();
        let len = s.len();
        self.push_undo();
        self.content = s;
        self.inline_mentions.clear();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    pub fn set_text_silent(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let s: SharedString = text.into();
        let len = s.len();
        self.content = s;
        self.inline_mentions.clear();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        cx.notify();
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    pub fn clear(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.content.is_empty() {
            self.push_undo();
        }
        self.content = "".into();
        self.inline_mentions.clear();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_layout = None;
        self.last_multiline_layout = None;
        self.last_bounds = None;
        self.last_scroll_x = px(0.);
        self.scroll_y = px(0.);
        self.needs_scroll_to_caret = false;
        self.preferred_x = None;
        self.is_selecting = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(EditSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            inline_mentions: self.inline_mentions.clone(),
        });
        if self.undo_stack.len() > 100 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.undo_stack.pop() {
            self.redo_stack.push(EditSnapshot {
                content: self.content.clone(),
                selected_range: self.selected_range.clone(),
                inline_mentions: self.inline_mentions.clone(),
            });
            self.content = prev.content;
            self.selected_range = prev.selected_range;
            self.inline_mentions = prev.inline_mentions;
            self.selection_reversed = false;
            self.marked_range = None;
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(InputChangedEvent {
                text: self.content.to_string(),
                cursor: self.cursor_offset(),
            });
            cx.notify();
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(next) = self.redo_stack.pop() {
            self.undo_stack.push(EditSnapshot {
                content: self.content.clone(),
                selected_range: self.selected_range.clone(),
                inline_mentions: self.inline_mentions.clone(),
            });
            self.content = next.content;
            self.selected_range = next.selected_range;
            self.inline_mentions = next.inline_mentions;
            self.selection_reversed = false;
            self.marked_range = None;
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(InputChangedEvent {
                text: self.content.to_string(),
                cursor: self.cursor_offset(),
            });
            cx.notify();
        }
    }

    fn submit(&mut self, _: &Submit, _window: &mut Window, cx: &mut Context<Self>) {
        let text = self.resolved_text().trim().to_string();
        if !text.is_empty() || self.allow_empty_submit {
            cx.emit(InputSubmitEvent { text });
        }
    }

    fn insert_newline(&mut self, _: &InsertNewline, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_multiline() {
            self.replace_text_in_range(None, "\n", window, cx);
        }
    }

    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertical(-1, true, window, cx);
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertical(1, true, window, cx);
    }

    /// Move the caret up (`delta < 0`) or down (`delta > 0`) by one visual line in multiline mode.
    pub fn move_vertical(
        &mut self,
        delta: isize,
        extend_selection: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_multiline() {
            return;
        }
        let Some(layout) = self.last_multiline_layout.as_ref() else {
            return;
        };
        if layout.content_text != self.content {
            return;
        }
        let cur = self.cursor_offset();
        let cur_pos = layout.position_for_index(cur);
        let target_x = self.preferred_x.unwrap_or(cur_pos.x);
        let line_h = layout.line_height;
        let target_y = if delta < 0 {
            if cur_pos.y < line_h * 0.5 {
                // Already on the first visual line -> move to start of text.
                let next = 0;
                self.preferred_x = Some(target_x);
                if extend_selection {
                    self.select_to_keeping_preferred_x(next, window, cx);
                } else {
                    self.move_to_keeping_preferred_x(next, window, cx);
                }
                return;
            }
            cur_pos.y - line_h * 0.5
        } else {
            let next_y = cur_pos.y + line_h * 1.5;
            if next_y >= layout.total_height {
                // Already on the last visual line -> move to end of text.
                let next = self.content.len();
                self.preferred_x = Some(target_x);
                if extend_selection {
                    self.select_to_keeping_preferred_x(next, window, cx);
                } else {
                    self.move_to_keeping_preferred_x(next, window, cx);
                }
                return;
            }
            next_y
        };
        let next =
            self.snap_out_of_mention(layout.closest_index_for_position(point(target_x, target_y)));
        self.preferred_x = Some(target_x);
        if extend_selection {
            self.select_to_keeping_preferred_x(next, window, cx);
        } else {
            self.move_to_keeping_preferred_x(next, window, cx);
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_multiline() {
            return;
        }
        let (Some(layout), Some(bounds)) = (
            self.last_multiline_layout.as_ref(),
            self.last_bounds.as_ref(),
        ) else {
            return;
        };
        let max_scroll = (layout.total_height - bounds.size.height).max(px(0.));
        if max_scroll <= px(0.) {
            return;
        }
        let dy = match event.delta {
            ScrollDelta::Pixels(p) => p.y,
            ScrollDelta::Lines(l) => l.y * window.line_height(),
        };
        let next = (self.scroll_y - dy).clamp(px(0.), max_scroll);
        if (next - self.scroll_y).abs() > px(0.01) {
            self.scroll_y = next;
            self.needs_scroll_to_caret = false;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn nav_up(&mut self, _: &NavUp, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputNavEvent {
            key: InputNavKey::Up,
        });
    }

    fn nav_down(&mut self, _: &NavDown, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputNavEvent {
            key: InputNavKey::Down,
        });
    }

    fn nav_tab(&mut self, _: &NavTab, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputNavEvent {
            key: InputNavKey::Tab,
        });
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx)
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx)
        }
    }

    fn word_left(&mut self, _: &WordLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(
            self.previous_word_boundary(self.cursor_offset()),
            window,
            cx,
        );
    }

    fn word_right(&mut self, _: &WordRight, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word_boundary(self.cursor_offset()), window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_word_left(
        &mut self,
        _: &SelectWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(
            self.previous_word_boundary(self.cursor_offset()),
            window,
            cx,
        );
    }

    fn select_word_right(
        &mut self,
        _: &SelectWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.next_word_boundary(self.cursor_offset()), window, cx);
    }

    fn current_line_start(&self, offset: usize) -> usize {
        if !self.is_multiline() {
            return 0;
        }
        let clamped = offset.min(self.content.len());
        self.content[..clamped]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0)
    }

    fn current_line_end(&self, offset: usize) -> usize {
        if !self.is_multiline() {
            return self.content.len();
        }
        let clamped = offset.min(self.content.len());
        self.content[clamped..]
            .find('\n')
            .map(|i| clamped + i)
            .unwrap_or(self.content.len())
    }

    fn select_to_beginning_of_line(
        &mut self,
        _: &SelectToBeginningOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.current_line_start(self.cursor_offset());
        self.select_to(target, window, cx);
    }

    fn select_to_end_of_line(
        &mut self,
        _: &SelectToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.current_line_end(self.cursor_offset());
        self.select_to(target, window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx)
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.current_line_start(self.cursor_offset());
        self.move_to(target, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.current_line_end(self.cursor_offset());
        self.move_to(target, window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let cur = self.cursor_offset();
            if let Some(m) = self
                .inline_mentions
                .iter()
                .find(|m| cur > m.range.start && cur <= m.range.end)
                .cloned()
            {
                self.selected_range = m.range.start..m.range.end;
                self.selection_reversed = false;
                self.replace_text_in_range(None, "", window, cx);
                return;
            }
            let prev = self.previous_boundary(cur);
            if cur == prev {
                return;
            }
            self.select_to(prev, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let cur = self.cursor_offset();
            if let Some(m) = self
                .inline_mentions
                .iter()
                .find(|m| cur >= m.range.start && cur < m.range.end)
                .cloned()
            {
                self.selected_range = m.range.start..m.range.end;
                self.selection_reversed = false;
                self.replace_text_in_range(None, "", window, cx);
                return;
            }
            let next = self.next_boundary(cur);
            if cur == next {
                return;
            }
            self.select_to(next, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete_word_backward(
        &mut self,
        _: &DeleteWordBackward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            let prev = self.previous_word_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                return;
            }
            self.select_to(prev, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_beginning_of_line(
        &mut self,
        _: &DeleteToBeginningOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            let start = self.current_line_start(self.cursor_offset());
            if self.cursor_offset() == start {
                return;
            }
            self.select_to(start, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_end_of_line(
        &mut self,
        _: &DeleteToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            let end = self.current_line_end(self.cursor_offset());
            if self.cursor_offset() >= end {
                return;
            }
            self.select_to(end, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        window.focus(&self.focus_handle, cx);
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), window, cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            let mut images = Vec::new();
            let mut image_paths = Vec::new();
            for entry in item.entries() {
                match entry {
                    ClipboardEntry::Image(img) => images.push(img.clone()),
                    ClipboardEntry::ExternalPaths(ext) => {
                        for p in &ext.0 {
                            if is_image_path(p) {
                                image_paths.push(p.clone());
                            }
                        }
                    }
                    ClipboardEntry::String(_) => {}
                }
            }
            if !images.is_empty() || !image_paths.is_empty() {
                cx.emit(InputPasteImageEvent {
                    images,
                    paths: image_paths,
                });
                return;
            }
            if let Some(text) = item.text() {
                let normalized = normalize_pasted_text(&text, self.is_multiline());
                self.replace_text_in_range(None, &normalized, window, cx);
            }
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.preferred_x = None;
        self.move_to_keeping_preferred_x(offset, window, cx);
    }

    fn move_to_keeping_preferred_x(
        &mut self,
        offset: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.needs_scroll_to_caret = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn snap_out_of_mention(&self, raw: usize) -> usize {
        if let Some(m) = self
            .inline_mentions
            .iter()
            .find(|m| raw > m.range.start && raw < m.range.end)
        {
            let mid = (m.range.start + m.range.end) / 2;
            return if raw < mid {
                m.range.start
            } else {
                m.range.end
            };
        }
        raw
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let Some(bounds) = self.last_bounds.as_ref() else {
            return 0;
        };
        if self.is_multiline() {
            let Some(layout) = self.last_multiline_layout.as_ref() else {
                return 0;
            };
            let rel_x = position.x - bounds.left();
            let rel_y = position.y - bounds.top() + self.scroll_y;
            let raw = layout.closest_index_for_position(point(rel_x, rel_y));
            return self.snap_out_of_mention(raw);
        }
        let Some(line) = self.last_layout.as_ref() else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        let raw = line.closest_index_for_x(position.x - bounds.left() + self.last_scroll_x);
        self.snap_out_of_mention(raw)
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.preferred_x = None;
        self.select_to_keeping_preferred_x(offset, window, cx);
    }

    fn select_to_keeping_preferred_x(
        &mut self,
        offset: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.needs_scroll_to_caret = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        if let Some(m) = self
            .inline_mentions
            .iter()
            .find(|m| offset > m.range.start && offset <= m.range.end)
        {
            return m.range.start;
        }
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        if let Some(m) = self
            .inline_mentions
            .iter()
            .find(|m| offset >= m.range.start && offset < m.range.end)
        {
            return m.range.end;
        }
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    fn previous_word_boundary(&self, offset: usize) -> usize {
        let prefix = &self.content[..offset.min(self.content.len())];
        let trimmed_len = prefix.trim_end().len();
        if trimmed_len == 0 {
            return 0;
        }
        prefix[..trimmed_len]
            .split_word_bound_indices()
            .rev()
            .find_map(|(idx, seg)| (!seg.trim().is_empty() && idx < trimmed_len).then_some(idx))
            .unwrap_or(0)
    }

    fn next_word_boundary(&self, offset: usize) -> usize {
        let clamped = offset.min(self.content.len());
        let suffix = &self.content[clamped..];
        let mut seen_word = false;
        for (idx, seg) in suffix.split_word_bound_indices() {
            let is_ws = seg.trim().is_empty();
            if !is_ws {
                if seen_word {
                    return clamped + idx;
                }
                seen_word = true;
            } else if seen_word {
                return clamped + idx;
            }
        }
        self.content.len()
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.push_undo();
        self.adjust_mentions_for_edit(range.clone(), new_text.len());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        self.preferred_x = None;
        self.needs_scroll_to_caret = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(InputChangedEvent {
            text: self.content.to_string(),
            cursor: self.cursor_offset(),
        });
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.adjust_mentions_for_edit(range.clone(), new_text.len());
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_length_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(insertion_start_utf16 + selected.start.min(inserted_length_utf16)
                        ..insertion_start_utf16 + selected.end.min(inserted_length_utf16)),
                )
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        self.preferred_x = None;
        self.needs_scroll_to_caret = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(InputChangedEvent {
            text: self.content.to_string(),
            cursor: self.cursor_offset(),
        });
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        if self.is_multiline() {
            let layout = self.last_multiline_layout.as_ref()?;
            if layout.content_text != self.content {
                return None;
            }
            let p_start = layout.position_for_index(range.start);
            let p_end = layout.position_for_index(range.end);
            let top = bounds.top() + p_start.y - self.scroll_y;
            let bottom = bounds.top() + p_end.y + layout.line_height - self.scroll_y;
            return Some(Bounds::from_corners(
                point(bounds.left() + p_start.x, top),
                point(bounds.left() + p_end.x.max(p_start.x + px(1.)), bottom),
            ));
        }
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.content {
            return None;
        }
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start) - self.last_scroll_x,
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end) - self.last_scroll_x,
                bounds.bottom(),
            ),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&pt)?;
        if self.is_multiline() {
            let layout = self.last_multiline_layout.as_ref()?;
            if layout.content_text != self.content {
                return None;
            }
            let utf8_index = layout
                .closest_index_for_position(point(line_point.x, line_point.y + self.scroll_y));
            return Some(self.offset_to_utf16(utf8_index));
        }
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.content {
            return None;
        }
        let utf8_index = last_layout.closest_index_for_x(line_point.x + self.last_scroll_x);
        Some(self.offset_to_utf16(utf8_index))
    }
}

fn normalize_pasted_text(text: &str, multiline: bool) -> String {
    if multiline {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.replace("\r\n", " ").replace(['\n', '\r'], " ")
    }
}

fn build_display_runs(input: &TextInput, style: &gpui::TextStyle) -> (SharedString, Vec<TextRun>) {
    let (display_text, text_color) = if input.content.is_empty() {
        (
            input.placeholder.clone(),
            rgb(input.placeholder_color_rgb).into(),
        )
    } else {
        (input.content.clone(), style.color)
    };

    let base_run = TextRun {
        len: display_text.len(),
        font: style.font(),
        color: text_color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let runs: Vec<TextRun> = if input.content.is_empty() {
        vec![base_run]
    } else {
        let mut cuts = vec![0usize, display_text.len()];
        for m in &input.inline_mentions {
            if m.range.start < m.range.end && m.range.end <= display_text.len() {
                cuts.push(m.range.start);
                cuts.push(m.range.end);
            }
        }
        if let Some(mr) = input.marked_range.as_ref()
            && mr.start < mr.end
            && mr.end <= display_text.len()
        {
            cuts.push(mr.start);
            cuts.push(mr.end);
        }
        cuts.sort_unstable();
        cuts.dedup();

        let mut built = Vec::new();
        for win in cuts.windows(2) {
            let (s, e) = (win[0], win[1]);
            if e <= s {
                continue;
            }
            let mut r = TextRun {
                len: e - s,
                ..base_run.clone()
            };
            if let Some(m) = input
                .inline_mentions
                .iter()
                .find(|m| s >= m.range.start && e <= m.range.end)
            {
                r.color = rgb(m.text_color).into();
            }
            if let Some(mr) = input.marked_range.as_ref()
                && s >= mr.start
                && e <= mr.end
            {
                r.underline = Some(UnderlineStyle {
                    color: Some(r.color),
                    thickness: px(1.0),
                    wavy: false,
                });
            }
            built.push(r);
        }
        if built.is_empty() {
            vec![base_run]
        } else {
            built
        }
    };
    (display_text, runs)
}

fn shape_multiline_layout(
    display_text: SharedString,
    content_text: SharedString,
    font_size: Pixels,
    runs: &[TextRun],
    wrap_width: Pixels,
    line_height: Pixels,
    window: &Window,
) -> MultilineLayout {
    let wrapped = window
        .text_system()
        .shape_text(display_text, font_size, runs, Some(wrap_width), None)
        .unwrap_or_default();
    let mut paragraphs = Vec::with_capacity(wrapped.len().max(1));
    let mut offset = 0usize;
    let mut y = px(0.);
    for wl in wrapped {
        let byte_start = offset;
        let byte_end = offset + wl.text.len();
        let h = wl.size(line_height).height.max(line_height);
        paragraphs.push(ShapedParagraph {
            byte_start,
            byte_end,
            line: wl,
            y_offset: y,
            height: h,
        });
        y += h;
        offset = byte_end + 1;
    }
    let total_height = y.max(line_height);
    MultilineLayout {
        paragraphs,
        line_height,
        total_height,
        content_text,
    }
}

fn measure_multiline_height(
    display_text: SharedString,
    font_size: Pixels,
    runs: &[TextRun],
    wrap_width: Pixels,
    line_height: Pixels,
    window: &Window,
) -> Pixels {
    let Ok(wrapped) =
        window
            .text_system()
            .shape_text(display_text, font_size, runs, Some(wrap_width), None)
    else {
        return line_height;
    };
    let mut total = px(0.);
    for wl in wrapped {
        total += wl.size(line_height).height.max(line_height);
    }
    total.max(line_height)
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    multiline: Option<MultilineLayout>,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
    scrollbar: Option<PaintQuad>,
    scroll_x: Pixels,
    scroll_y: Pixels,
    badges: Vec<(Pixels, Pixels, String, u32, u32)>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let max_lines = self.input.read(cx).max_lines;
        if let Some(max_lines) = max_lines {
            let input_entity = self.input.clone();
            let mut style = Style::default();
            style.size.width = relative(1.).into();
            let layout_id = window.request_measured_layout(
                style,
                move |known_dimensions, available_space, window, cx| {
                    let line_h = window.line_height();
                    let width =
                        known_dimensions
                            .width
                            .unwrap_or_else(|| match available_space.width {
                                AvailableSpace::Definite(w) => w,
                                _ => px(600.),
                            });
                    let wrap_w = (width - px(8.)).max(px(40.));
                    let input = input_entity.read(cx);
                    let text_style = window.text_style();
                    let font_size = text_style.font_size.to_pixels(window.rem_size());
                    let (display_text, runs) = build_display_runs(input, &text_style);
                    let total_h = measure_multiline_height(
                        display_text,
                        font_size,
                        &runs,
                        wrap_w,
                        line_h,
                        window,
                    );
                    let max_h = line_h * max_lines as f32;
                    let height = total_h.clamp(line_h, max_h);
                    size(width, height)
                },
            );
            (layout_id, ())
        } else {
            let mut style = Style::default();
            style.size.width = relative(1.).into();
            style.size.height = window.line_height().into();
            (window.request_layout(style, [], cx), ())
        }
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let selected_range = input.selected_range.clone();
        let cursor_idx = input.cursor_offset();
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_h = window.line_height();
        let (display_text, runs) = build_display_runs(input, &style);

        if input.is_multiline() {
            let wrap_w = (bounds.size.width - px(8.)).max(px(40.));
            let ml = shape_multiline_layout(
                display_text,
                input.content.clone(),
                font_size,
                &runs,
                wrap_w,
                line_h,
                window,
            );
            let max_scroll = (ml.total_height - bounds.size.height).max(px(0.));
            let mut scroll_y = input.scroll_y.clamp(px(0.), max_scroll);
            let caret_pos = if input.content.is_empty() {
                point(px(0.), px(0.))
            } else {
                ml.position_for_index(cursor_idx)
            };
            if input.needs_scroll_to_caret && max_scroll > px(0.) {
                if caret_pos.y < scroll_y {
                    scroll_y = caret_pos.y;
                } else if caret_pos.y + line_h > scroll_y + bounds.size.height {
                    scroll_y =
                        (caret_pos.y + line_h - bounds.size.height).clamp(px(0.), max_scroll);
                }
            }

            let badges: Vec<(Pixels, Pixels, String, u32, u32)> = if input.content.is_empty() {
                Vec::new()
            } else {
                input
                    .inline_mentions
                    .iter()
                    .filter(|m| m.range.start < input.content.len())
                    .map(|m| {
                        let p = ml.position_for_index(m.range.start);
                        (
                            bounds.left() + p.x,
                            bounds.top() + p.y - scroll_y,
                            m.badge_text.clone(),
                            m.badge_bg,
                            m.badge_fg,
                        )
                    })
                    .collect()
            };

            let (selections, cursor) = if selected_range.is_empty() {
                let caret_top = bounds.top() + caret_pos.y - scroll_y;
                (
                    Vec::new(),
                    Some(fill(
                        Bounds::new(
                            point(bounds.left() + caret_pos.x, caret_top),
                            size(px(2.), line_h),
                        ),
                        rgb(input.focus_color_rgb),
                    )),
                )
            } else {
                (
                    ml.selection_quads(
                        &selected_range,
                        bounds,
                        scroll_y,
                        rgba((input.focus_color_rgb << 8) | 0x44),
                    ),
                    None,
                )
            };

            let scrollbar = if max_scroll > px(0.) && ml.total_height > px(0.) {
                let ratio = (bounds.size.height / ml.total_height).clamp(0.15, 1.0);
                let thumb_h = (bounds.size.height * ratio).max(px(18.));
                let track = (bounds.size.height - thumb_h).max(px(0.));
                let thumb_y = bounds.top() + track * (scroll_y / max_scroll);
                let mut q = fill(
                    Bounds::new(
                        point(bounds.right() - px(3.), thumb_y),
                        size(px(3.), thumb_h),
                    ),
                    rgba((input.placeholder_color_rgb << 8) | 0x66),
                );
                q.corner_radii = Corners::all(px(1.5));
                Some(q)
            } else {
                None
            };

            return PrepaintState {
                line: None,
                multiline: Some(ml),
                cursor,
                selections,
                scrollbar,
                scroll_x: px(0.),
                scroll_y,
                badges,
            };
        }

        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let cursor_pos = if input.content.is_empty() {
            px(0.)
        } else {
            line.x_for_index(cursor_idx)
        };
        let visible_width = (bounds.size.width - px(4.)).max(px(1.));
        let scroll_x = if cursor_pos > visible_width {
            cursor_pos - visible_width
        } else {
            px(0.)
        };

        let badges: Vec<(Pixels, Pixels, String, u32, u32)> = if input.content.is_empty() {
            Vec::new()
        } else {
            input
                .inline_mentions
                .iter()
                .filter(|m| m.range.start < input.content.len())
                .map(|m| {
                    (
                        bounds.left() + line.x_for_index(m.range.start) - scroll_x,
                        bounds.top(),
                        m.badge_text.clone(),
                        m.badge_bg,
                        m.badge_fg,
                    )
                })
                .collect()
        };

        let (selections, cursor) = if selected_range.is_empty() {
            (
                Vec::new(),
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_pos - scroll_x, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    rgb(input.focus_color_rgb),
                )),
            )
        } else {
            let sel_start = (line.x_for_index(selected_range.start) - scroll_x).max(px(0.));
            let sel_end =
                (line.x_for_index(selected_range.end) - scroll_x).clamp(px(0.), bounds.size.width);
            (
                vec![fill(
                    Bounds::from_corners(
                        point(bounds.left() + sel_start, bounds.top()),
                        point(bounds.left() + sel_end, bounds.bottom()),
                    ),
                    rgba((input.focus_color_rgb << 8) | 0x44),
                )],
                None,
            )
        };

        PrepaintState {
            line: Some(line),
            multiline: None,
            cursor,
            selections,
            scrollbar: None,
            scroll_x,
            scroll_y: px(0.),
            badges,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let line_h = window.line_height();

        if let Some(ml) = prepaint.multiline.take() {
            let scroll_y = prepaint.scroll_y;
            let selections = std::mem::take(&mut prepaint.selections);
            let cursor = prepaint.cursor.take();
            let scrollbar = prepaint.scrollbar.take();
            let badges = std::mem::take(&mut prepaint.badges);
            let is_focused = focus_handle.is_focused(window);

            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                for sel in selections {
                    window.paint_quad(sel);
                }
                for para in &ml.paragraphs {
                    let top = bounds.origin.y + para.y_offset - scroll_y;
                    let bottom = top + para.height;
                    if bottom < bounds.top() || top > bounds.bottom() {
                        continue;
                    }
                    let _ = para.line.paint(
                        point(bounds.origin.x, top),
                        line_h,
                        gpui::TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
                for (bx, by, btext, bbg, bfg) in &badges {
                    if *by + line_h < bounds.top() || *by > bounds.bottom() {
                        continue;
                    }
                    paint_inline_monogram_badge(*bx, *by, line_h, btext, *bbg, *bfg, window, cx);
                }
                if is_focused && let Some(c) = cursor {
                    window.paint_quad(c);
                }
                if let Some(sb) = scrollbar {
                    window.paint_quad(sb);
                }
            });

            self.input.update(cx, |input, _cx| {
                input.last_layout = None;
                input.last_multiline_layout = Some(ml);
                input.last_bounds = Some(bounds);
                input.last_scroll_x = px(0.);
                input.scroll_y = scroll_y;
                input.needs_scroll_to_caret = false;
            });
            return;
        }

        for sel in prepaint.selections.drain(..) {
            window.paint_quad(sel);
        }
        let line = prepaint.line.take().unwrap();
        let scroll_x = prepaint.scroll_x;
        let _ = line.paint(
            point(bounds.origin.x - scroll_x, bounds.origin.y),
            line_h,
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        );
        for (bx, by, btext, bbg, bfg) in &prepaint.badges {
            paint_inline_monogram_badge(*bx, *by, line_h, btext, *bbg, *bfg, window, cx);
        }

        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }

        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_multiline_layout = None;
            input.last_bounds = Some(bounds);
            input.last_scroll_x = scroll_x;
            input.needs_scroll_to_caret = false;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let root = if self.is_multiline() {
            div().w_full().min_w_0().overflow_hidden()
        } else {
            div().flex().flex_1().min_w_0().overflow_hidden()
        };
        let base = root
            .key_context("DiveTextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_backward))
            .on_action(cx.listener(Self::delete_to_beginning_of_line))
            .on_action(cx.listener(Self::delete_to_end_of_line))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_to_beginning_of_line))
            .on_action(cx.listener(Self::select_to_end_of_line))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::insert_newline))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::nav_up))
            .on_action(cx.listener(Self::nav_down))
            .on_action(cx.listener(Self::nav_tab))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .text_color(rgb(self.text_color_rgb));

        let base = if self.compact {
            base.text_xs().line_height(px(18.))
        } else {
            base.text_sm().line_height(px(22.))
        };

        if self.borderless {
            if self.compact {
                base.py_0p5().child(TextElement { input: cx.entity() })
            } else {
                base.py_1().child(TextElement { input: cx.entity() })
            }
        } else {
            base.rounded_lg()
                .bg(rgb(self.bg_color_rgb))
                .border_1()
                .border_color(if focused {
                    rgb(self.focus_color_rgb)
                } else {
                    rgb(self.border_color_rgb)
                })
                .px_3()
                .py_2()
                .child(TextElement { input: cx.entity() })
        }
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_pasted_text;

    #[test]
    fn paste_normalization_preserves_newlines_in_multiline_and_flattens_in_single_line() {
        assert_eq!(
            normalize_pasted_text("line1\r\nline2\rline3\n", true),
            "line1\nline2\nline3\n"
        );
        assert_eq!(
            normalize_pasted_text("line1\r\nline2\nline3", false),
            "line1 line2 line3"
        );
    }
}

use crate::text_input::{INLINE_BADGE_SPACER, paint_inline_monogram_badge};
use dive_proto::ThreadId;
use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, FocusHandle, GlobalElementId,
    Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, Modifiers, MouseButton,
    MouseDownEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollHandle, SharedString, StyledText,
    TextLayout, TransformationMatrix, Window, fill, point, px, rgb, size,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::rc::Rc;

#[derive(Clone, Debug, Default)]
enum SelectionMode {
    #[default]
    None,
    Drag {
        anchor_content: Point<Pixels>,
        head_content: Point<Pixels>,
    },
    BlockRange {
        block_id: SharedString,
        range: Range<usize>,
    },
}

#[derive(Default)]
struct TextSelectionInner {
    mode: SelectionMode,
    dragging: bool,
    next_order: usize,
    chunks: BTreeMap<usize, String>,
    pending_link: Option<(Point<Pixels>, String)>,
    frame_link_hitboxes: Vec<(Hitbox, String)>,
}

/// Shared selection controller for all [`SelectableText`] blocks inside a conversation.
/// Supports both single-block and cross-block multi-paragraph drag selection, double-click
/// word selection, triple-click paragraph selection, and ordered clipboard extraction.
#[derive(Clone, Default)]
pub struct TextSelection {
    inner: Rc<RefCell<TextSelectionInner>>,
}

impl TextSelection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call once at the start of rendering the conversation list so block order stays deterministic.
    pub fn begin_frame(&self) {
        let mut st = self.inner.borrow_mut();
        st.next_order = 0;
        st.chunks.clear();
        st.frame_link_hitboxes.clear();
    }

    pub fn register_link_hitboxes(&self, hitboxes: &[(Hitbox, String)]) {
        if hitboxes.is_empty() {
            return;
        }
        let mut st = self.inner.borrow_mut();
        st.frame_link_hitboxes.extend(hitboxes.iter().cloned());
    }

    /// Returns the link target currently under the mouse pointer, if any.
    pub fn hovered_link(&self, window: &Window) -> Option<String> {
        let st = self.inner.borrow();
        st.frame_link_hitboxes
            .iter()
            .find(|(hb, _)| hb.is_hovered(window))
            .map(|(_, target)| target.clone())
    }

    fn set_pending_link(&self, pos: Point<Pixels>, target: String) {
        self.inner.borrow_mut().pending_link = Some((pos, target));
    }

    fn clear_pending_link(&self) {
        self.inner.borrow_mut().pending_link = None;
    }

    fn take_pending_link(&self) -> Option<(Point<Pixels>, String)> {
        self.inner.borrow_mut().pending_link.take()
    }

    pub fn next_order(&self) -> usize {
        let mut st = self.inner.borrow_mut();
        let id = st.next_order;
        st.next_order += 1;
        id
    }

    pub fn is_dragging(&self) -> bool {
        self.inner.borrow().dragging
    }

    pub fn has_selection(&self) -> bool {
        let st = self.inner.borrow();
        !st.chunks.is_empty() || !matches!(st.mode, SelectionMode::None)
    }

    pub fn clear(&self) -> bool {
        let mut st = self.inner.borrow_mut();
        let had = !matches!(st.mode, SelectionMode::None) || st.dragging || !st.chunks.is_empty();
        st.mode = SelectionMode::None;
        st.dragging = false;
        st.chunks.clear();
        st.pending_link = None;
        had
    }

    pub fn start_drag(&self, window_pos: Point<Pixels>, scroll_offset: Point<Pixels>) {
        let content_pt = window_pos - scroll_offset;
        let mut st = self.inner.borrow_mut();
        st.mode = SelectionMode::Drag {
            anchor_content: content_pt,
            head_content: content_pt,
        };
        st.dragging = true;
        st.chunks.clear();
    }

    pub fn update_drag(&self, window_pos: Point<Pixels>, scroll_offset: Point<Pixels>) -> bool {
        let mut st = self.inner.borrow_mut();
        if !st.dragging {
            return false;
        }
        let content_pt = window_pos - scroll_offset;
        if let SelectionMode::Drag { head_content, .. } = &mut st.mode {
            *head_content = content_pt;
            return true;
        }
        false
    }

    pub fn end_drag(&self) -> bool {
        let mut st = self.inner.borrow_mut();
        if !st.dragging {
            return false;
        }
        st.dragging = false;
        // Collapse zero-distance click into cleared selection.
        if let SelectionMode::Drag {
            anchor_content,
            head_content,
        } = st.mode
            && (anchor_content.x - head_content.x).abs() < px(2.0)
            && (anchor_content.y - head_content.y).abs() < px(2.0)
        {
            st.mode = SelectionMode::None;
            st.chunks.clear();
        }
        true
    }

    pub fn select_block_range(&self, block_id: SharedString, range: Range<usize>) {
        let mut st = self.inner.borrow_mut();
        st.dragging = false;
        st.chunks.clear();
        if range.start < range.end {
            st.mode = SelectionMode::BlockRange { block_id, range };
        } else {
            st.mode = SelectionMode::None;
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let st = self.inner.borrow();
        if st.chunks.is_empty() {
            return None;
        }
        let joined = st
            .chunks
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
            .replace("\u{2003}\u{2009}", "")
            .replace(INLINE_BADGE_SPACER, "");
        (!joined.is_empty()).then_some(joined)
    }

    fn record_chunk(&self, order: usize, slice: Option<&str>) {
        let mut st = self.inner.borrow_mut();
        match slice {
            Some(s) if !s.is_empty() => {
                st.chunks.insert(order, s.to_string());
            }
            _ => {
                st.chunks.remove(&order);
            }
        }
    }
}

/// Material Icon Theme-inspired file-type icons painted inline next to file links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileIconKind {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Json,
    Toml,
    Markdown,
    Shell,
    Go,
    Sql,
    Yaml,
    Generic,
}

impl FileIconKind {
    pub fn from_filename(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        let ext = lower.rsplit('.').next().unwrap_or("");
        match ext {
            "rs" => Self::Rust,
            "ts" | "tsx" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" => Self::Python,
            "json" | "jsonc" => Self::Json,
            "toml" => Self::Toml,
            "md" | "mdx" => Self::Markdown,
            "sh" | "bash" | "zsh" => Self::Shell,
            "go" => Self::Go,
            "sql" | "sqlite" => Self::Sql,
            "yml" | "yaml" => Self::Yaml,
            _ => Self::Generic,
        }
    }

    pub fn color(self, is_dark: bool) -> u32 {
        match (self, is_dark) {
            (Self::Rust, true) => 0xde7a42,
            (Self::Rust, false) => 0xb85623,
            (Self::TypeScript, true) => 0x569cd6,
            (Self::TypeScript, false) => 0x2b6cb0,
            (Self::JavaScript, true) => 0xd9b44a,
            (Self::JavaScript, false) => 0xa17c1a,
            (Self::Python, true) => 0x5fa2d6,
            (Self::Python, false) => 0x2d6d9e,
            (Self::Json, true) => 0xcfa34c,
            (Self::Json, false) => 0x99721f,
            (Self::Toml, true) => 0xa39589,
            (Self::Toml, false) => 0x6b5d52,
            (Self::Markdown, true) => 0x6ba7c4,
            (Self::Markdown, false) => 0x2f6c88,
            (Self::Shell, true) => 0x63b87c,
            (Self::Shell, false) => 0x2f855a,
            (Self::Go, true) => 0x52b6cc,
            (Self::Go, false) => 0x247d91,
            (Self::Sql, true) => 0xb084d4,
            (Self::Sql, false) => 0x764ba2,
            (Self::Yaml, true) => 0xc97676,
            (Self::Yaml, false) => 0x9b3b3b,
            (Self::Generic, true) => 0x8b92a5,
            (Self::Generic, false) => 0x64748b,
        }
    }

    pub fn svg_bytes(self) -> (&'static str, &'static [u8]) {
        match self {
            // Classic Material Icon Theme Rust gear + R mark
            Self::Rust => (
                "file-icon/rust.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.2"/><path d="M12 2.2v2.1M12 19.7v2.1M2.2 12h2.1M19.7 12h2.1M5.1 5.1l1.5 1.5M17.4 17.4l1.5 1.5M18.9 5.1l-1.5 1.5M6.6 17.4l-1.5 1.5"/><path d="M9.2 15.5V8.5h3.3a2.1 2.1 0 0 1 0 4.2H9.2m3.1 0 2.5 2.8"/></svg>"##,
            ),
            Self::TypeScript | Self::JavaScript | Self::Python | Self::Go => (
                "file-icon/code.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m8 9-3 3 3 3"/><path d="m16 9 3 3-3 3"/><path d="m13.5 6-3 12"/></svg>"##,
            ),
            Self::Json | Self::Toml | Self::Yaml => (
                "file-icon/braces.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M8 3H7a2 2 0 0 0-2 2v5a2 2 0 0 1-2 2 2 2 0 0 1 2 2v5c0 1.1.9 2 2 2h1"/><path d="M16 21h1a2 2 0 0 0 2-2v-5c0-1.1.9-2 2-2a2 2 0 0 1-2-2V5a2 2 0 0 0-2-2h-1"/></svg>"##,
            ),
            Self::Shell => (
                "file-icon/shell.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" x2="20" y1="19" y2="19"/></svg>"##,
            ),
            Self::Sql => (
                "file-icon/sql.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="12" cy="5" rx="8" ry="3"/><path d="M4 5v14c0 1.66 3.58 3 8 3s8-1.34 8-3V5"/><path d="M4 12c0 1.66 3.58 3 8 3s8-1.34 8-3"/></svg>"##,
            ),
            Self::Markdown | Self::Generic => (
                "file-icon/doc.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M8 13h8"/><path d="M8 17h5"/></svg>"##,
            ),
        }
    }
}

/// Inline vector icon painted at the start of a file or web link span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkIcon {
    File(FileIconKind),
    Web,
    GitHub,
}

impl LinkIcon {
    fn color(self, is_dark: bool) -> u32 {
        match self {
            Self::File(kind) => kind.color(is_dark),
            Self::Web => {
                if is_dark {
                    0x62a9bd
                } else {
                    0x2a6f82
                }
            }
            Self::GitHub => {
                if is_dark {
                    0x9aa4b2
                } else {
                    0x4b5563
                }
            }
        }
    }

    fn svg_bytes(self) -> (&'static str, &'static [u8]) {
        match self {
            Self::File(kind) => kind.svg_bytes(),
            Self::Web => (
                "link-icon/globe.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9.5"/><path d="M12 2.5a14 14 0 0 0 0 19 14 14 0 0 0 0-19"/><path d="M2.5 12h19"/></svg>"##,
            ),
            Self::GitHub => (
                "link-icon/github.svg",
                br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M15 22v-4a4.8 4.8 0 0 0-1-3.5c3 0 6-2 6-5.5.08-1.25-.27-2.48-1-3.5.28-1.15.28-2.35 0-3.5 0 0-1 0-3 1.5-2.64-.5-5.36-.5-8 0C6 2 5 2 5 2c-.3 1.15-.3 2.35 0 3.5A5.403 5.403 0 0 0 4 9c0 3.5 3 5.5 6 5.5-.39.49-.68 1.05-.85 1.65-.17.6-.22 1.23-.15 1.85v4"/><path d="M9 18c-4.51 2-5-2-7-2"/></svg>"##,
            ),
        }
    }
}

/// Compact rounded monogram badge painted inline at the start of a session mention.
#[derive(Clone, Debug)]
pub struct InlineBadge {
    pub text: String,
    pub bg: u32,
    pub fg: u32,
}

/// Interactive link metadata attached to a [`SelectableText`] span.
#[derive(Clone, Debug)]
pub struct LinkSpan {
    pub byte_range: Range<usize>,
    pub target: String,
    pub icon: Option<LinkIcon>,
    pub badge: Option<InlineBadge>,
}

type SessionClickCallback = Rc<dyn Fn(ThreadId, &mut App)>;
pub type LinkClickCallback = Rc<dyn Fn(&str, Modifiers, &mut Window, &mut App)>;

/// Shared rendering context passed into markdown/message builders so every text run
/// gets I-beam hover cursor, drag/click selection, clickable links, and Cmd+C copy automatically.
#[derive(Clone)]
pub struct TextSelectContext {
    pub selection: TextSelection,
    pub scroll_handle: ScrollHandle,
    pub focus_handle: FocusHandle,
    pub selection_bg: Hsla,
    pub is_dark: bool,
    pub on_session_click: Option<SessionClickCallback>,
    pub on_link_click: Option<LinkClickCallback>,
    pub url_titles: Rc<HashMap<String, String>>,
}

impl TextSelectContext {
    pub fn wrap_styled(
        &self,
        id: impl Into<SharedString>,
        styled: StyledText,
        plain_text: impl Into<SharedString>,
    ) -> SelectableText {
        SelectableText {
            id: id.into(),
            order: self.selection.next_order(),
            styled,
            plain_text: plain_text.into(),
            selection: self.selection.clone(),
            scroll_handle: self.scroll_handle.clone(),
            focus_handle: self.focus_handle.clone(),
            selection_bg: self.selection_bg,
            is_dark: self.is_dark,
            links: Vec::new(),
            on_session_click: self.on_session_click.clone(),
            on_link_click: self.on_link_click.clone(),
        }
    }

    pub fn wrap_styled_with_links(
        &self,
        id: impl Into<SharedString>,
        styled: StyledText,
        plain_text: impl Into<SharedString>,
        links: Vec<LinkSpan>,
    ) -> SelectableText {
        let mut el = self.wrap_styled(id, styled, plain_text);
        el.links = links;
        el
    }

    pub fn wrap_plain(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
    ) -> SelectableText {
        let s: SharedString = text.into();
        self.wrap_styled(id, StyledText::new(s.clone()), s)
    }
}

pub struct SelectableText {
    id: SharedString,
    order: usize,
    styled: StyledText,
    plain_text: SharedString,
    selection: TextSelection,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    selection_bg: Hsla,
    is_dark: bool,
    links: Vec<LinkSpan>,
    on_session_click: Option<SessionClickCallback>,
    on_link_click: Option<LinkClickCallback>,
}

pub struct SelectablePrepaint {
    hitbox: Hitbox,
    link_hitboxes: Vec<(Hitbox, String)>,
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = SelectablePrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(self.id.clone()))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.styled.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.styled
            .prepaint(id, inspector_id, bounds, state, window, cx);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        let layout = self.styled.layout();
        let line_h = layout.line_height();
        let mut link_hitboxes = Vec::with_capacity(self.links.len());
        let plain = self.plain_text.as_ref();
        for link in &self.links {
            if link.target.trim().is_empty() || link.byte_range.start >= link.byte_range.end {
                continue;
            }
            let start = clamp_char_boundary(plain, link.byte_range.start);
            let end = clamp_char_boundary(plain, link.byte_range.end);
            let Some(p0) = layout.position_for_index(start) else {
                continue;
            };
            let p1 = layout.position_for_index(end).unwrap_or_else(|| {
                point(bounds.right(), (bounds.bottom() - line_h).max(bounds.top()))
            });
            if (p0.y - p1.y).abs() < px(1.0) {
                let right = p1.x.max(p0.x + px(4.0));
                let lb = Bounds::from_corners(p0, point(right, p0.y + line_h));
                link_hitboxes.push((
                    window.insert_hitbox(lb, HitboxBehavior::Normal),
                    link.target.clone(),
                ));
            } else {
                // First wrapped line segment
                if bounds.right() > p0.x {
                    let lb = Bounds::from_corners(p0, point(bounds.right(), p0.y + line_h));
                    link_hitboxes.push((
                        window.insert_hitbox(lb, HitboxBehavior::Normal),
                        link.target.clone(),
                    ));
                }
                // Middle full-width lines (if link spans 3+ wrapped lines)
                let mid_top = p0.y + line_h;
                if p1.y > mid_top + px(0.5) {
                    let lb = Bounds::from_corners(
                        point(bounds.left(), mid_top),
                        point(bounds.right(), p1.y),
                    );
                    link_hitboxes.push((
                        window.insert_hitbox(lb, HitboxBehavior::Normal),
                        link.target.clone(),
                    ));
                }
                // Final wrapped line segment
                if p1.x > bounds.left() + px(1.0) {
                    let lb = Bounds::from_corners(
                        point(bounds.left(), p1.y),
                        point(p1.x, p1.y + line_h),
                    );
                    link_hitboxes.push((
                        window.insert_hitbox(lb, HitboxBehavior::Normal),
                        link.target.clone(),
                    ));
                }
            }
        }
        SelectablePrepaint {
            hitbox,
            link_hitboxes,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.set_cursor_style(CursorStyle::IBeam, &prepaint.hitbox);
        for (lhb, _) in &prepaint.link_hitboxes {
            window.set_cursor_style(CursorStyle::PointingHand, lhb);
        }
        self.selection
            .register_link_hitboxes(&prepaint.link_hitboxes);

        let layout = self.styled.layout().clone();
        let text = self.plain_text.as_ref();
        let scroll_offset = self.scroll_handle.offset();
        let selected_range = self.compute_selected_range(&layout, bounds, scroll_offset, text);

        if let Some(ref r) = selected_range {
            self.selection.record_chunk(self.order, text.get(r.clone()));
        } else {
            self.selection.record_chunk(self.order, None);
        }

        let _ = layout.paint_background(window, cx);
        if let Some(range) = selected_range {
            paint_selection_quads(&layout, bounds, range, self.selection_bg, window);
        }
        let _ = layout.paint_foreground(window, cx);

        // Paint crisp Material-style file-type SVGs, web/GitHub link icons, or session badges.
        let line_h = layout.line_height();
        let icon_sz = px(13.0);
        for link in &self.links {
            let Some(pos) = layout.position_for_index(link.byte_range.start) else {
                continue;
            };
            if let Some(badge) = &link.badge {
                paint_inline_monogram_badge(
                    pos.x,
                    pos.y,
                    line_h,
                    &badge.text,
                    badge.bg,
                    badge.fg,
                    window,
                    cx,
                );
            } else if let Some(kind) = link.icon {
                let (svg_path, svg_data) = kind.svg_bytes();
                let icon_y = pos.y + (line_h - icon_sz) / 2.0;
                let icon_bounds = Bounds {
                    origin: point(pos.x, icon_y),
                    size: size(icon_sz, icon_sz),
                };
                let _ = window.paint_svg(
                    icon_bounds,
                    SharedString::from(svg_path),
                    Some(svg_data),
                    TransformationMatrix::unit(),
                    rgb(kind.color(self.is_dark)).into(),
                    cx,
                );
            }
        }

        let hitbox = prepaint.hitbox.clone();
        let down_links = prepaint.link_hitboxes.clone();
        let selection = self.selection.clone();
        let scroll_handle = self.scroll_handle.clone();
        let focus_handle = self.focus_handle.clone();
        let block_id = self.id.clone();
        let plain_text = self.plain_text.clone();
        let current_view = window.current_view();

        window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || ev.button != MouseButton::Left
                || !hitbox.is_hovered(window)
            {
                return;
            }
            window.focus(&focus_handle, cx);
            match ev.click_count {
                2 => {
                    selection.clear_pending_link();
                    let ix = closest_char_index(&layout, ev.position, plain_text.as_ref());
                    let range = word_range_at(plain_text.as_ref(), ix);
                    selection.select_block_range(block_id.clone(), range);
                }
                3.. => {
                    selection.clear_pending_link();
                    selection.select_block_range(block_id.clone(), 0..plain_text.len());
                }
                _ => {
                    if let Some((_, target)) =
                        down_links.iter().find(|(lhb, _)| lhb.is_hovered(window))
                    {
                        selection.set_pending_link(ev.position, target.clone());
                    } else {
                        selection.clear_pending_link();
                    }
                    selection.start_drag(ev.position, scroll_handle.offset());
                }
            }
            cx.stop_propagation();
            cx.notify(current_view);
        });

        if !prepaint.link_hitboxes.is_empty() {
            let sel_click = self.selection.clone();
            let on_session = self.on_session_click.clone();
            let on_link = self.on_link_click.clone();
            let up_view = window.current_view();
            window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left {
                    return;
                }
                let Some((down_pos, target)) = sel_click.take_pending_link() else {
                    return;
                };
                // Only activate link on a clean click (not after dragging a text selection).
                let moved = (ev.position.x - down_pos.x).abs() >= px(5.0)
                    || (ev.position.y - down_pos.y).abs() >= px(5.0);
                if moved {
                    return;
                }
                sel_click.clear();
                if let Some(raw_id) = target.strip_prefix("session:") {
                    if let Ok(uuid) = uuid::Uuid::parse_str(raw_id)
                        && let Some(cb) = &on_session
                    {
                        cb(ThreadId(uuid), cx);
                    }
                } else if let Some(cb) = &on_link {
                    cb(&target, ev.modifiers, window, cx);
                } else {
                    open_link_target_external(&target);
                }
                cx.stop_propagation();
                cx.notify(up_view);
            });
        }
    }
}

pub fn open_link_target_external(raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let open_arg = if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
    {
        trimmed.to_string()
    } else {
        let stripped = trimmed.strip_prefix("file://").unwrap_or(trimmed);
        let no_frag = stripped.split('#').next().unwrap_or(stripped);
        strip_trailing_line_col(no_frag).to_string()
    };
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(&open_arg).spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open")
        .arg(&open_arg)
        .spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", &open_arg])
        .spawn();
}

fn strip_trailing_line_col(path: &str) -> &str {
    // Strip trailing `:123` or `:123-456` or `:123:4` line/col suffixes when opening local files.
    let mut cur = path;
    for _ in 0..2 {
        if let Some((head, tail)) = cur.rsplit_once(':')
            && !tail.is_empty()
            && tail.chars().all(|c| c.is_ascii_digit() || c == '-')
        {
            cur = head;
        } else {
            break;
        }
    }
    cur
}

impl SelectableText {
    fn compute_selected_range(
        &self,
        layout: &TextLayout,
        bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        text: &str,
    ) -> Option<Range<usize>> {
        if text.is_empty() {
            return None;
        }
        let mode = self.selection.inner.borrow().mode.clone();
        match mode {
            SelectionMode::None => None,
            SelectionMode::BlockRange { block_id, range } => {
                if block_id != self.id {
                    return None;
                }
                let start = clamp_char_boundary(text, range.start.min(text.len()));
                let end = clamp_char_boundary(text, range.end.min(text.len()));
                (start < end).then_some(start..end)
            }
            SelectionMode::Drag {
                anchor_content,
                head_content,
            } => {
                let a = anchor_content + scroll_offset;
                let b = head_content + scroll_offset;
                if (a.x - b.x).abs() < px(2.0) && (a.y - b.y).abs() < px(2.0) {
                    return None;
                }
                let (top_pt, bot_pt) = if a.y < b.y || (a.y == b.y && a.x <= b.x) {
                    (a, b)
                } else {
                    (b, a)
                };

                if bounds.bottom() <= top_pt.y || bounds.top() >= bot_pt.y {
                    return None;
                }
                if bounds.top() >= top_pt.y && bounds.bottom() <= bot_pt.y {
                    return Some(0..text.len());
                }

                let start = if top_pt.y < bounds.top() {
                    0
                } else {
                    closest_char_index(layout, top_pt, text)
                };
                let end = if bot_pt.y > bounds.bottom() {
                    text.len()
                } else {
                    closest_char_index(layout, bot_pt, text)
                };
                let (lo, hi) = if start <= end {
                    (start, end)
                } else {
                    (end, start)
                };
                (lo < hi).then_some(lo..hi)
            }
        }
    }
}

fn closest_char_index(layout: &TextLayout, pos: Point<Pixels>, text: &str) -> usize {
    let raw = match layout.index_for_position(pos) {
        Ok(ix) | Err(ix) => ix,
    };
    clamp_char_boundary(text, raw.min(text.len()))
}

fn clamp_char_boundary(text: &str, mut ix: usize) -> usize {
    ix = ix.min(text.len());
    while ix > 0 && !text.is_char_boundary(ix) {
        ix -= 1;
    }
    ix
}

fn paint_selection_quads(
    layout: &TextLayout,
    bounds: Bounds<Pixels>,
    range: Range<usize>,
    bg: Hsla,
    window: &mut Window,
) {
    let line_h = layout.line_height();
    let start_pos = layout
        .position_for_index(range.start)
        .unwrap_or(bounds.origin);
    let end_pos = layout
        .position_for_index(range.end)
        .unwrap_or_else(|| point(bounds.right(), (bounds.bottom() - line_h).max(bounds.top())));

    if (start_pos.y - end_pos.y).abs() < px(1.0) {
        let x0 = start_pos.x.min(end_pos.x);
        let x1 = start_pos.x.max(end_pos.x);
        if x1 > x0 {
            window.paint_quad(selection_quad(
                Bounds::from_corners(point(x0, start_pos.y), point(x1, start_pos.y + line_h)),
                bg,
            ));
        }
        return;
    }

    // First line: start_pos.x .. bounds.right()
    if bounds.right() > start_pos.x {
        window.paint_quad(selection_quad(
            Bounds::from_corners(
                point(start_pos.x, start_pos.y),
                point(bounds.right(), start_pos.y + line_h),
            ),
            bg,
        ));
    }
    // Middle full lines
    let mid_top = start_pos.y + line_h;
    if end_pos.y > mid_top + px(0.5) {
        window.paint_quad(selection_quad(
            Bounds::from_corners(
                point(bounds.left(), mid_top),
                point(bounds.right(), end_pos.y),
            ),
            bg,
        ));
    }
    // Last line: bounds.left() .. end_pos.x
    if end_pos.x > bounds.left() {
        window.paint_quad(selection_quad(
            Bounds::from_corners(
                point(bounds.left(), end_pos.y),
                point(end_pos.x, end_pos.y + line_h),
            ),
            bg,
        ));
    }
}

fn selection_quad(bounds: Bounds<Pixels>, bg: Hsla) -> PaintQuad {
    fill(bounds, bg)
}

fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_ascii_alphanumeric() || c == '_' {
        1
    } else if c.is_alphanumeric() {
        2
    } else {
        3
    }
}

/// Select the contiguous word/token around UTF-8 byte index `ix`.
pub fn word_range_at(text: &str, ix: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let ix = clamp_char_boundary(text, ix.min(text.len()));
    let pivot_ix = if ix == text.len() {
        text.char_indices().next_back().map_or(0, |(i, _)| i)
    } else {
        ix
    };
    let Some(ch) = text[pivot_ix..].chars().next() else {
        return 0..0;
    };
    let cls = char_class(ch);
    let mut start = pivot_ix;
    for (i, c) in text[..pivot_ix].char_indices().rev() {
        if char_class(c) == cls {
            start = i;
        } else {
            break;
        }
    }
    let mut end = pivot_ix + ch.len_utf8();
    for (rel, c) in text[end..].char_indices() {
        if char_class(c) == cls {
            end = pivot_ix + ch.len_utf8() + rel + c.len_utf8();
        } else {
            break;
        }
    }
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_range_selects_identifiers_and_cjk() {
        let s = "hello foo_bar_123 中文测试!";
        assert_eq!(&s[word_range_at(s, 8)], "foo_bar_123");
        let cjk_pos = s.find('文').unwrap();
        assert_eq!(&s[word_range_at(s, cjk_pos)], "中文测试");
    }

    #[test]
    fn selection_collects_chunks_in_visual_order() {
        let sel = TextSelection::new();
        sel.begin_frame();
        let o0 = sel.next_order();
        let o1 = sel.next_order();
        sel.record_chunk(o1, Some("second line"));
        sel.record_chunk(o0, Some("first line"));
        assert_eq!(
            sel.selected_text().as_deref(),
            Some("first line\nsecond line")
        );
        assert!(sel.clear());
        assert_eq!(sel.selected_text(), None);
    }
}

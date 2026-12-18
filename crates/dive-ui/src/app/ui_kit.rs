use crate::appearance::ThemePalette;
use crate::icons::{Icon, icon};
use gpui::{Div, FontWeight, MouseButton, SharedString, Stateful, div, prelude::*, px, rgb};

pub fn icon_btn_hover(id: impl Into<SharedString>, size_px: f32, hover_bg: u32) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex_shrink_0()
        .size(px(size_px))
        .rounded_md()
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(rgb(hover_bg)))
}

pub fn popover_card(id: &'static str, width_px: f32, theme: ThemePalette) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .w(px(width_px))
        .p_2()
        .rounded_xl()
        .bg(rgb(theme.surface_overlay))
        .border_1()
        .border_color(rgb(theme.border_strong))
        .shadow_2xl()
        .flex()
        .flex_col()
        .gap_1p5()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

pub fn section_heading(text: impl Into<SharedString>, theme: ThemePalette) -> Div {
    div()
        .px_2p5()
        .pt_0p5()
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(theme.text_muted))
        .child(text.into())
}

pub fn divider(theme: ThemePalette) -> Div {
    div().my_1().h(px(1.0)).w_full().bg(rgb(theme.border))
}

pub fn settings_card(theme: ThemePalette) -> Div {
    div()
        .rounded_xl()
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
}

pub fn pill_switch(id: impl Into<SharedString>, on: bool, theme: ThemePalette) -> Stateful<Div> {
    div()
        .id(id.into())
        .w(px(36.0))
        .h(px(20.0))
        .px(px(2.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if on {
            rgb(theme.accent)
        } else {
            rgb(theme.border_strong)
        })
        .flex()
        .flex_row()
        .items_center()
        .when(on, |el| el.justify_end())
        .when(!on, |el| el.justify_start())
        .child(div().size(px(16.0)).rounded_full().bg(rgb(0xffffff)))
}

pub fn menu_row(
    id: &'static str,
    row_icon: Icon,
    label: &'static str,
    destructive: bool,
    theme: ThemePalette,
) -> Stateful<Div> {
    let hover_bg = if destructive {
        theme.error_surface
    } else {
        theme.row_hover
    };
    let text_col = if destructive {
        theme.error
    } else {
        theme.text_secondary
    };
    let icon_col = if destructive {
        theme.error
    } else {
        theme.text_muted
    };
    div()
        .id(id)
        .w_full()
        .px_2p5()
        .py_1p5()
        .rounded_md()
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)))
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .text_xs()
        .text_color(rgb(text_col))
        .child(icon(row_icon, 13.0, icon_col))
        .child(label)
}

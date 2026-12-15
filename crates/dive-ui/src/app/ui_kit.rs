use crate::icons::{Icon, icon};
use gpui::{Div, FontWeight, MouseButton, SharedString, Stateful, div, prelude::*, px, rgb, rgba};

pub fn icon_btn(id: impl Into<SharedString>, size_px: f32) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex_shrink_0()
        .size(px(size_px))
        .rounded_md()
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(|s| s.bg(rgb(0x1a1d27)))
}

pub fn popover_card(id: &'static str, width_px: f32) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .w(px(width_px))
        .p_2()
        .rounded_xl()
        .bg(rgb(0x161820))
        .border_1()
        .border_color(rgba(0xffffff1c))
        .shadow_2xl()
        .flex()
        .flex_col()
        .gap_1p5()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

pub fn section_heading(text: impl Into<SharedString>) -> Div {
    div()
        .px_2p5()
        .pt_0p5()
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(0x6b7280))
        .child(text.into())
}

pub fn divider() -> Div {
    div().my_1().h(px(1.0)).w_full().bg(rgb(0x222532))
}

pub fn settings_card() -> Div {
    div()
        .rounded_xl()
        .bg(rgb(0x14161e))
        .border_1()
        .border_color(rgb(0x222532))
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
}

pub fn pill_switch(id: &'static str, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(36.0))
        .h(px(20.0))
        .px(px(2.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if on { rgb(0x2563eb) } else { rgb(0x262a38) })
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
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .px_2p5()
        .py_1p5()
        .rounded_md()
        .cursor_pointer()
        .hover(move |s| {
            s.bg(if destructive {
                rgb(0x2d171c)
            } else {
                rgb(0x232736)
            })
        })
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .text_xs()
        .text_color(if destructive {
            rgb(0xf87171)
        } else {
            rgb(0xe5e7eb)
        })
        .child(icon(
            row_icon,
            13.0,
            if destructive { 0xf87171 } else { 0x8b92a5 },
        ))
        .child(label)
}

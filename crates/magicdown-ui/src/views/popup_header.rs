//! Shared chrome for the three floating popups (A capture, B progress, C completion): one
//! header with the same tile, type scale, spacing and close affordance on every card.

use crate::icons::{AppIcon, app_icon};
use crate::theme::{AppPalette, TypographyExt};
use gpui::*;
use gpui_component::tooltip::Tooltip;
use std::rc::Rc;

/// Header height including its bottom divider (logical px).
pub const POPUP_HEADER_HEIGHT: f32 = 56.0;
/// Icon tile edge.
const TILE: f32 = 28.0;
/// Visible close button edge.
const CLOSE_VISUAL: f32 = 24.0;
/// Close hit target edge (>= 24 px; larger than the visual so the X is easy to hit).
pub const CLOSE_HIT_TARGET: f32 = 32.0;

/// Tab index of the close button: after every form field and footer action.
pub const CLOSE_TAB_INDEX: isize = 10;

/// Close callback shared by the click, the keyboard (Enter/Space on the focused X) and `Esc`.
pub type CloseFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub struct PopupHeader {
    pub id: &'static str,
    pub icon: AppIcon,
    pub tile_fg: Hsla,
    pub tile_bg: Hsla,
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
    /// Localized "Close (Esc)" tooltip.
    pub close_label: &'static str,
    /// Focus handle of the close button so `Tab` reaches it.
    pub close_focus: FocusHandle,
    /// Where the X sits in the window's tab order. Cards that only have a close action use
    /// [`CLOSE_TAB_INDEX`]; the capture dialog puts it after its fields and footer.
    pub close_tab_index: isize,
    pub on_close: CloseFn,
}

impl PopupHeader {
    pub fn render(self, palette: AppPalette, window: &Window) -> impl IntoElement {
        let close_focused = self.close_focus.is_focused(window);
        let on_click = self.on_close.clone();
        let on_key = self.on_close.clone();
        let close_label = self.close_label;
        let header_id = self.id;
        let title_tip = self.title.clone();
        let subtitle_tip = self
            .subtitle
            .clone()
            .unwrap_or_else(|| SharedString::from(""));
        div()
            .id(self.id)
            .h(px(POPUP_HEADER_HEIGHT))
            .flex_shrink_0()
            .pl_5()
            .pr_3()
            .border_b_1()
            .border_color(palette.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            // Drag handle: the title area only, so pressing the X never starts a window move.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        window.start_window_move();
                    })
                    .child(
                        div()
                            .w(px(TILE))
                            .h(px(TILE))
                            .flex_shrink_0()
                            .rounded_lg()
                            .bg(self.tile_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(app_icon(self.icon, 14.0, self.tile_fg)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                // Title step (16 px) on every card, so it always outranks the
                                // 13 px filename lines below it.
                                div()
                                    .id(SharedString::from(format!("{header_id}-title")))
                                    .type_title()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text)
                                    .truncate()
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(title_tip.clone()).build(window, cx)
                                    })
                                    .child(self.title),
                            )
                            .children(self.subtitle.map(|subtitle| {
                                div()
                                    .id(SharedString::from(format!("{header_id}-subtitle")))
                                    .type_caption()
                                    .text_color(palette.readable_secondary())
                                    .truncate()
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(subtitle_tip.clone()).build(window, cx)
                                    })
                                    .child(subtitle)
                            })),
                    ),
            )
            // Close: 32 px hit target around a 24 px visual, focusable (Tab) and Enter/Space.
            .child(
                div()
                    .id(SharedString::from(format!("{}-close", self.id)))
                    .track_focus(
                        &self
                            .close_focus
                            .clone()
                            .tab_stop(true)
                            .tab_index(self.close_tab_index),
                    )
                    .focus(move |style| crate::a11y::focus_ring_style(style, palette))
                    .w(px(CLOSE_HIT_TARGET))
                    .h(px(CLOSE_HIT_TARGET))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .tooltip(move |window, cx| Tooltip::new(close_label).build(window, cx))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        on_click(window, cx);
                    })
                    .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                        if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            on_key(window, cx);
                        }
                    })
                    .child(
                        div()
                            .w(px(CLOSE_VISUAL))
                            .h(px(CLOSE_VISUAL))
                            .rounded_md()
                            .border_1()
                            .border_color(if close_focused {
                                palette.focus_ring
                            } else {
                                hsla(0., 0., 0., 0.)
                            })
                            .bg(if close_focused {
                                palette.surface_hover
                            } else {
                                hsla(0., 0., 0., 0.)
                            })
                            .hover(move |s| s.bg(palette.surface_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(app_icon(AppIcon::Close, 12.0, palette.text_muted)),
                    ),
            )
    }
}

/// Keyboard contract shared by the popups: `Esc` closes, `Tab`/`Shift+Tab` move focus.
/// Returns `true` when the key was handled.
pub fn handle_popup_key(
    ev: &KeyDownEvent,
    on_close: &CloseFn,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    match ev.keystroke.key.as_str() {
        "escape" => {
            on_close(window, cx);
            true
        }
        "tab" if ev.keystroke.modifiers.shift => {
            window.focus_prev();
            true
        }
        "tab" => {
            window.focus_next();
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tab_tests {
    #[test]
    fn popup_tab_order() {
        use crate::views::capture_popup as a;
        let capture = [
            0,
            a::CAPTURE_CANCEL_TAB_INDEX,
            a::CAPTURE_START_TAB_INDEX,
            a::CAPTURE_CLOSE_TAB_INDEX,
        ];
        assert!(capture.windows(2).all(|pair| pair[0] < pair[1]));
        let progress = [super::CLOSE_TAB_INDEX];
        assert_eq!(progress, [10]);
    }
}

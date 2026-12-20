use crate::a11y::{ControlExt, Surface};
use crate::i18n::{TextKey, tr};
use crate::icons::{AppIcon, app_icon};
use crate::platform::{self, open_path, reveal_in_explorer};
use crate::state::AppState;
use crate::text_metrics::{BODY_STRONG_ADVANCE, MONO_ADVANCE, wrapped_lines};
use crate::theme::{
    AppPalette, FONT_MONO, FONT_UI, TypographyExt, format_bytes, format_duration, format_speed,
};
use crate::views::popup_header::{
    CloseFn, POPUP_HEADER_HEIGHT, PopupHeader, handle_popup_key,
};
use gpui::*;
use gpui_component::scroll::{Scrollbar, ScrollbarShow};
use magicdown_protocol::DaemonCommand;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Fixed width of the completion card (logical px); height is content derived.
pub const COMPLETION_POPUP_SIZE: (f32, f32) = (560.0, 252.0);

/// Tab order for popup C: copy path -> opt-out -> footer copy/open folder/open file -> X.
const C_COPY_PATH_TAB: isize = Surface::AddDialog.base() + 20;
const C_DONT_SHOW_TAB: isize = Surface::AddDialog.base() + 30;
const C_FOOTER_COPY_TAB: isize = Surface::AddDialog.base() + 40;
const C_OPEN_FOLDER_TAB: isize = Surface::AddDialog.base() + 50;
const C_OPEN_FILE_TAB: isize = Surface::AddDialog.base() + 60;
pub const C_CLOSE_TAB: isize = Surface::AddDialog.base() + 900;

const FRAME: f32 = 2.0;
const HEADER_HEIGHT: f32 = POPUP_HEADER_HEIGHT;
const BODY_PX: f32 = 20.0;
const BODY_PT: f32 = 12.0;
const BODY_PB: f32 = 12.0;
const BODY_GAP: f32 = 16.0;
const RING_SIZE: f32 = 60.0;
const TEXT_GAP: f32 = 4.0;
const LINE_HEIGHT: f32 = 18.0;
const PATH_MX: f32 = 20.0;
const PATH_MB: f32 = 12.0;
const PATH_PX: f32 = 10.0;
const PATH_PY: f32 = 6.0;
const PATH_GAP: f32 = 8.0;
const PATH_ICON: f32 = 12.0;
const PATH_COPY: f32 = 22.0;
const FOOTER_HEIGHT: f32 = 54.0;

fn completion_subline(data: &crate::state::CompletionPopupData, loc: crate::i18n::Locale) -> String {
    format!(
        "{} · {} {} · {} {}",
        format_bytes(data.size_bytes),
        tr(loc, TextKey::CompletionFinishedIn),
        format_duration(data.duration_secs, loc),
        tr(loc, TextKey::CompletionAverage),
        format_speed(data.avg_speed_bps)
    )
}

fn completion_path(data: &crate::state::CompletionPopupData) -> String {
    data.save_dir
        .join(&data.filename)
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string()
}

/// Height that fits every wrapped line of the completion card: filename, metadata subline and
/// the full path. The shell clamps it to the monitor work area (body scrolls if capped) and
/// keeps the bottom-right corner fixed while the card grows upward.
pub fn desired_height(state: &AppState) -> f32 {
    let Some(data) = state.current_completion() else {
        return COMPLETION_POPUP_SIZE.1;
    };
    let loc = state.locale();
    let subline = completion_subline(data, loc);
    let path = completion_path(data);
    let width = COMPLETION_POPUP_SIZE.0;
    let body_inner = width - 2.0 * BODY_PX - FRAME;
    let text_width = (body_inner - RING_SIZE - BODY_GAP).max(120.0);
    let name_lines = wrapped_lines(&data.filename, text_width, BODY_STRONG_ADVANCE);
    let subline_lines = wrapped_lines(&subline, text_width, MONO_ADVANCE);
    let text_height =
        name_lines as f32 * LINE_HEIGHT + TEXT_GAP + subline_lines as f32 * LINE_HEIGHT;
    let body_height = BODY_PT + BODY_PB + text_height.max(RING_SIZE);
    let pill_inner = width - 2.0 * PATH_MX - FRAME - 2.0 * PATH_PX;
    let path_width = (pill_inner - PATH_ICON - PATH_COPY - 2.0 * PATH_GAP).max(80.0);
    let path_lines = wrapped_lines(&path, path_width, MONO_ADVANCE);
    let pill_height =
        FRAME + 2.0 * PATH_PY + (path_lines as f32 * LINE_HEIGHT).max(PATH_COPY);
    let content = FRAME + HEADER_HEIGHT + body_height + pill_height + PATH_MB + FOOTER_HEIGHT;
    COMPLETION_POPUP_SIZE.1.max(content)
}
/// Default auto-hide delay for a completion card.
pub const COMPLETION_AUTO_HIDE: Duration = Duration::from_secs(15);
const AUTO_HIDE_TICK: Duration = Duration::from_millis(200);

/// Pure countdown state for the completion card: 15 seconds from when a card is shown, paused
/// while the pointer is over the card, restarted for every new completion, and fully inert
/// when the "auto-hide" setting is off.
#[derive(Debug, Clone)]
pub struct CompletionAutoHide {
    remaining: Duration,
    hovered: bool,
    last_tick: Option<Instant>,
    shown_id: Option<String>,
}

impl CompletionAutoHide {
    pub fn new() -> Self {
        Self {
            remaining: COMPLETION_AUTO_HIDE,
            hovered: false,
            last_tick: None,
            shown_id: None,
        }
    }

    /// Starts a fresh 15-second countdown when a different completion becomes visible.
    pub fn sync_completion(&mut self, id: &str, now: Instant) {
        if self.shown_id.as_deref() != Some(id) {
            self.shown_id = Some(id.to_string());
            self.remaining = COMPLETION_AUTO_HIDE;
            self.last_tick = Some(now);
        }
    }

    fn settle(&mut self, now: Instant) {
        if let Some(last) = self.last_tick {
            let elapsed = now.saturating_duration_since(last);
            self.remaining = self.remaining.saturating_sub(elapsed);
        }
        self.last_tick = Some(now);
    }

    /// Hover entry settles the running time up to that instant and freezes the countdown;
    /// leaving hover resumes from the untouched remaining time.
    pub fn set_hovered(&mut self, hovered: bool, now: Instant) {
        if self.hovered == hovered {
            return;
        }
        if hovered {
            self.settle(now);
        } else {
            self.last_tick = Some(now);
        }
        self.hovered = hovered;
    }

    /// Advances by wall-clock time. Returns `true` once the countdown reaches zero while the
    /// setting is enabled and the pointer is not over the card.
    pub fn tick(&mut self, now: Instant, enabled: bool) -> bool {
        if !enabled || self.hovered {
            self.last_tick = Some(now);
            return false;
        }
        self.settle(now);
        self.remaining.is_zero()
    }

    pub fn reset(&mut self) {
        self.remaining = COMPLETION_AUTO_HIDE;
        self.hovered = false;
        self.last_tick = None;
        self.shown_id = None;
    }

    #[cfg(test)]
    pub fn remaining(&self) -> Duration {
        self.remaining
    }
}

impl Default for CompletionAutoHide {
    fn default() -> Self {
        Self::new()
    }
}

fn effective_hovered(
    hwnd: Option<isize>,
    gpui_hovered: bool,
    cursor_over_window: impl FnOnce(isize) -> bool,
) -> bool {
    match hwnd {
        Some(hwnd) => cursor_over_window(hwnd),
        None => gpui_hovered,
    }
}

/// Floating "Download complete" card (window `C`). One card per finished download, driven by the
/// same `StatusChanged` event stream the list uses; closing it only clears the popup state.
///
/// Non-activating like the progress card; clicking it activates the window so `Esc` dismisses it
/// and `Tab` reaches the close button. Self-dismisses after 15 seconds unless paused by hover
/// or disabled in Settings.
pub struct CompletionPopupView {
    state: Entity<AppState>,
    ipc: crate::ipc_client::IpcClient,
    focus_handle: FocusHandle,
    close_focus: FocusHandle,
    body_scroll: ScrollHandle,
    auto_hide: CompletionAutoHide,
    /// GPUI root hover state; Windows also checks the real cursor over the card window so
    /// hovering a child button never resumes the countdown.
    pointer_over: bool,
    hwnd: Option<isize>,
    _observe: Subscription,
    /// Wakes the auto-hide task when this card entity is dropped, so a task parked on
    /// `notified()` while auto-hide is disabled exits instead of leaking forever.
    _release: Subscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoHideLoopAction {
    Tick,
    WaitForChange,
    Exit,
}

/// Maps the auto-hide task's view update result: `Err` means the popup view was dropped and the
/// task must end (previously treated as "disabled", parking it on `notified()` forever).
fn auto_hide_loop_action(enabled: Result<bool, ()>) -> AutoHideLoopAction {
    match enabled {
        Ok(true) => AutoHideLoopAction::Tick,
        Ok(false) => AutoHideLoopAction::WaitForChange,
        Err(()) => AutoHideLoopAction::Exit,
    }
}

impl CompletionPopupView {
    pub fn new(
        state: Entity<AppState>,
        ipc: crate::ipc_client::IpcClient,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tick_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let observe_notify = tick_notify.clone();
        let observe = cx.observe(&state, move |_, _, cx| {
            // Waking the idle auto-hide task lets it resume when the setting is toggled on.
            observe_notify.notify_one();
            cx.notify();
        });
        let mut auto_hide = CompletionAutoHide::new();
        let now = Instant::now();
        if let Some(id) = state.read(cx).current_completion().map(|d| d.id.clone()) {
            auto_hide.sync_completion(&id, now);
        }
        let timer_view = cx.entity().downgrade();
        let timer_notify = tick_notify.clone();
        cx.spawn(async move |_this, cx| {
            loop {
                let enabled = timer_view.update(cx, |this, cx| {
                    this.state.read(cx).settings.completion_popup_auto_hide
                });
                match auto_hide_loop_action(enabled.map_err(|_| ())) {
                    AutoHideLoopAction::Exit => break,
                    AutoHideLoopAction::WaitForChange => {
                        // Auto-hide is off: sleep until the state (setting/card) changes or the
                        // view is released, instead of waking 5 times a second for a pinned card.
                        timer_notify.notified().await;
                        continue;
                    }
                    AutoHideLoopAction::Tick => {}
                }
                cx.background_executor().timer(AUTO_HIDE_TICK).await;
                if timer_view
                    .update(cx, |this, cx| this.auto_hide_tick(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let release_notify = tick_notify.clone();
        let release = cx.on_release(move |_, _| release_notify.notify_one());
        Self {
            state,
            ipc,
            focus_handle: cx.focus_handle(),
            close_focus: cx.focus_handle(),
            body_scroll: ScrollHandle::new(),
            auto_hide,
            pointer_over: false,
            hwnd: platform::window_hwnd(window),
            _observe: observe,
            _release: release,
        }
    }

    fn auto_hide_tick(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let (current_id, enabled) = {
            let st = self.state.read(cx);
            (
                st.current_completion().map(|d| d.id.clone()),
                st.settings.completion_popup_auto_hide,
            )
        };
        let Some(current_id) = current_id else {
            return;
        };
        if !enabled {
            return;
        }
        self.auto_hide.sync_completion(&current_id, now);
        // On Windows the real cursor hit-test (WindowFromPoint) is authoritative: gpui's
        // `on_hover` only re-evaluates on mouse-move events and can stay true after the
        // pointer leaves the non-activating card, which would pause auto-hide forever.
        let hovered = effective_hovered(self.hwnd, self.pointer_over, platform::cursor_over_window);
        self.auto_hide.set_hovered(hovered, now);
        if self.auto_hide.tick(now, enabled) {
            self.state.update(cx, |s, cx| {
                s.dismiss_completion();
                cx.notify();
            });
            self.auto_hide.reset();
            self.pointer_over = false;
        }
    }

    fn close_fn(&self) -> CloseFn {
        let state = self.state.clone();
        Rc::new(move |window: &mut Window, cx: &mut App| {
            // FIFO: dismissing shows the next queued card; only the last one closes the window.
            if !dismiss(&state, cx) {
                window.remove_window();
            }
        })
    }
}

/// Close path shared by the card's close button and a Win32-initiated close (Alt+F4, which
/// reaches this activating card as `WM_CLOSE`): drops the shown card and reports whether
/// another one is queued. The caller closes the window (the shell reopens it for the next card).
pub fn dismiss(state: &Entity<AppState>, cx: &mut App) -> bool {
    state.update(cx, |s, cx| {
        s.dismiss_completion();
        cx.notify();
        s.completion_visible()
    })
}

impl Render for CompletionPopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let st = self.state.read(cx);
        let loc = st.locale();
        let palette = AppPalette::resolve(st.settings.theme, window.appearance());
        let Some(data) = st.current_completion().cloned() else {
            // No pending completion: the shell closes this window on the next state tick.
            return div().size_full().into_any_element();
        };
        // FIFO: "1 / N" tells the user more cards are waiting; dismissing advances the queue.
        let queued = st.completion_queue.len();
        let counter = (queued > 1).then(|| format!("1 / {queued}"));
        let subline = completion_subline(&data, loc);
        let path_text = completion_path(&data);
        let path_for_copy = path_text.clone();
        let path_for_footer_copy = path_text.clone();
        let file_path = data.save_dir.join(&data.filename);
        let folder_path = data.save_dir.clone();
        let dont_show = !st.settings.completion_popup_enabled;

        let st_dont = self.state.clone();
        let ipc_dont = self.ipc.clone();
        let on_close = self.close_fn();
        let on_key_close = on_close.clone();
        let header = PopupHeader {
            id: "completion-popup-header",
            icon: AppIcon::CircleCheck,
            tile_fg: palette.ok_text,
            tile_bg: palette.ok_soft,
            title: tr(loc, TextKey::CompletionTitle).into(),
            // FIFO queue position lives in the shared header's caption line.
            subtitle: counter.map(Into::into),
            close_label: tr(loc, TextKey::PopupClose),
            close_focus: self.close_focus.clone(),
            close_tab_index: C_CLOSE_TAB,
            on_close,
        }
        .render(palette, window);

        let tile = div()
            .id("completion-popup")
            .size_full()
            .font_family(FONT_UI)
            .track_focus(&self.focus_handle)
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                this.pointer_over = *hovered;
                cx.notify();
            }))
            .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                if handle_popup_key(ev, &on_key_close, window, cx) {
                    cx.stop_propagation();
                }
            })
            // Non-activating window: a click is the user's explicit request for keyboard focus.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    // `is_window_active` is GPUI's own flag and can already be true for these
                    // NOACTIVATE cards; ask Win32 who really owns the foreground.
                    if !crate::platform::popup_is_foreground(window) {
                        crate::platform::allow_popup_activation(window);
                        window.activate_window();
                    }
                    if !this.close_focus.is_focused(window) {
                        this.focus_handle.focus(window);
                    }
                    cx.notify();
                }),
            )
            .child(
                div()
                    .relative()
                    .size_full()
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(header)
                    // Scroll container: normally sized to every wrapped line; if the work area
                    // caps the card, the body scrolls instead of clipping the card content.
                    .child(
                        div()
                            .id("completion-popup-body")
                            .flex_1()
                            .min_h_0()
                            .track_scroll(&self.body_scroll)
                            .overflow_y_scroll()
                            .child(
                        div()
                            .px_5()
                            .pt_3()
                            .pb_3()
                            .flex()
                            .items_center()
                            .gap_4()
                            // Soft accent -> violet gradient ring with a dark inner disc.
                            .child(
                                div()
                                    .w(px(60.))
                                    .h(px(60.))
                                    .rounded_full()
                                    .bg(linear_gradient(
                                        135.,
                                        linear_color_stop(palette.accent, 0.0),
                                        linear_color_stop(palette.accent_hover, 1.0),
                                    ))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .w(px(52.))
                                            .h(px(52.))
                                            .rounded_full()
                                            .bg(palette.surface)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(app_icon(
                                                AppIcon::Check,
                                                24.0,
                                                palette.accent_text,
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .type_body_strong()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text)
                                            .child(data.filename.clone()),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .type_body()
                                            .font_family(FONT_MONO)
                                            .text_color(palette.readable_secondary())
                                            .child(subline),
                                    ),
                            ),
                    )
                    // Path pill
                    .child(
                        div()
                            .mx_5()
                            .mb_3()
                            .px_2p5()
                            .py_1p5()
                            .rounded_lg()
                            .bg(palette.bg)
                            .border_1()
                            .border_color(palette.border_subtle)
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                app_icon(AppIcon::Folder, 12.0, palette.text_secondary),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .font_family(FONT_MONO)
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .child(path_text.clone()),
                            )
                            .child(
                                div()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .rounded_md()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .a11y_dyn(
                                        &self.state,
                                        cx,
                                        palette,
                                        SharedString::from("completion-copy-path"),
                                        tr(loc, TextKey::CompletionCopyPath).into(),
                                        C_COPY_PATH_TAB,
                                        true,
                                        move |_, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                path_for_copy.clone(),
                                            ));
                                        },
                                    )
                                    .child(
                                        app_icon(AppIcon::Copy, 12.0, palette.text_secondary),
                                    ),
                            ),
                    ),
                    )
                    // Footer
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(palette.border_subtle)
                            .bg(palette.sidebar)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .min_h(px(24.))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .a11y_dyn(
                                        &self.state,
                                        cx,
                                        palette,
                                        SharedString::from("completion-dont-show-again"),
                                        tr(loc, TextKey::CompletionDontShowAgain).into(),
                                        C_DONT_SHOW_TAB,
                                        true,
                                        move |window, cx| {
                                            let mut settings = st_dont.read(cx).settings.clone();
                                            settings.completion_popup_enabled = false;
                                            ipc_dont.send(DaemonCommand::UpdateSettings(settings));
                                            st_dont.update(cx, |s, cx| {
                                                // Persisted meaning unchanged: a global opt-out.
                                                s.disable_completion_popup();
                                                cx.notify();
                                            });
                                            window.remove_window();
                                        },
                                    )
                                    .child(
                                        div()
                                            .w(px(15.))
                                            .h(px(15.))
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(if dont_show {
                                                palette.accent_hover
                                            } else {
                                                palette.text_muted
                                            })
                                            .bg(if dont_show {
                                                palette.accent
                                            } else {
                                                hsla(0., 0., 0., 0.)
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .children(dont_show.then(|| {
                                                app_icon(AppIcon::Check, 12.0, palette.on_accent)
                                            })),
                                    )
                                    .child(
                                        div()
                                            .whitespace_nowrap()
                                            .type_body()
                                            .text_color(palette.readable_secondary())
                                            .child(tr(loc, TextKey::CompletionDontShowAgain)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .w(px(30.))
                                            .h(px(30.))
                                            .rounded_lg()
                                            .bg(palette.bg)
                                            .border_1()
                                            .border_color(palette.border)
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .a11y_dyn(
                                                &self.state,
                                                cx,
                                                palette,
                                                SharedString::from("completion-footer-copy"),
                                                tr(loc, TextKey::CompletionCopyPath).into(),
                                                C_FOOTER_COPY_TAB,
                                                true,
                                                {
                                                    let path = path_for_footer_copy.clone();
                                                    move |_, cx| {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(path.clone()),
                                                        );
                                                    }
                                                },
                                            )
                                            .child(
                                                app_icon(AppIcon::Copy, 12.0, palette.text_secondary),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px_3()
                                            .py_1p5()
                                            .rounded_lg()
                                            .bg(palette.bg)
                                            .border_1()
                                            .border_color(palette.border)
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .cursor_pointer()
                                            .whitespace_nowrap()
                                            .type_body()
                                            .text_color(palette.readable_secondary())
                                            .a11y_dyn(
                                                &self.state,
                                                cx,
                                                palette,
                                                SharedString::from("completion-open-folder"),
                                                tr(loc, TextKey::CompletionOpenFolder).into(),
                                                C_OPEN_FOLDER_TAB,
                                                true,
                                                move |_, _| {
                                                    reveal_in_explorer(&folder_path);
                                                },
                                            )
                                            .child(tr(loc, TextKey::CompletionOpenFolder)),
                                    )
                                    .child(
                                        div()
                                            .px_4()
                                            .py_1p5()
                                            .rounded_lg()
                                            .bg(palette.accent)
                                            .hover(move |s| s.bg(palette.accent_hover))
                                            .cursor_pointer()
                                            .whitespace_nowrap()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .type_body()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.on_accent)
                                            .a11y_dyn(
                                                &self.state,
                                                cx,
                                                palette,
                                                SharedString::from("completion-open-file"),
                                                tr(loc, TextKey::CompletionOpen).into(),
                                                C_OPEN_FILE_TAB,
                                                true,
                                                move |_, _| {
                                                    open_path(&file_path);
                                                },
                                            )
                                            .child(app_icon(
                                                AppIcon::ExternalLink,
                                                12.0,
                                                palette.on_accent,
                                            ))
                                            .child(tr(loc, TextKey::CompletionOpen)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(HEADER_HEIGHT))
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .child(
                                Scrollbar::vertical(&self.body_scroll)
                                    .id("completion-popup-scrollbar")
                                    .scrollbar_show(ScrollbarShow::Always),
                            ),
                    ),
            );

        tile.into_any_element()
    }
}

#[cfg(test)]
mod auto_hide_tests {
    // Explicit import: no glob, so GPUI's element builder surface does not hit recursion limits.
    use super::{
        AutoHideLoopAction, COMPLETION_POPUP_SIZE, CompletionAutoHide, auto_hide_loop_action,
        desired_height,
    };
    use crate::placement::{MonitorArea, Rect, corner_popup_rect};
    use crate::state::{AppState, CompletionPopupData};
    use magicdown_protocol::LocaleMode;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn auto_hide_fires_after_fifteen_seconds() {
        let base = Instant::now();
        let mut timer = CompletionAutoHide::new();
        timer.sync_completion("a", base);
        assert!(!timer.tick(base + Duration::from_secs(14), true));
        assert!(!timer.tick(base + Duration::from_millis(14_999), true));
        assert!(timer.tick(base + Duration::from_secs(15), true));
    }

    #[test]
    fn hover_pauses_the_countdown_and_resumes_with_the_remaining_time() {
        let base = Instant::now();
        let mut timer = CompletionAutoHide::new();
        timer.sync_completion("a", base);
        assert!(!timer.tick(base + Duration::from_secs(10), true));
        assert_eq!(timer.remaining(), Duration::from_secs(5));
        // Pointer enters: time over the card must not eat into the remaining 5 seconds.
        timer.set_hovered(true, base + Duration::from_secs(10));
        assert!(!timer.tick(base + Duration::from_secs(20), true));
        assert!(!timer.tick(base + Duration::from_secs(40), true));
        assert_eq!(timer.remaining(), Duration::from_secs(5));
        // Pointer leaves: the 5 seconds resume from the leave instant.
        timer.set_hovered(false, base + Duration::from_secs(40));
        assert!(!timer.tick(base + Duration::from_millis(44_900), true));
        assert!(timer.tick(base + Duration::from_secs(45), true));
    }

    #[test]
    fn a_new_completion_restarts_the_full_countdown() {
        let base = Instant::now();
        let mut timer = CompletionAutoHide::new();
        timer.sync_completion("a", base);
        assert!(!timer.tick(base + Duration::from_secs(12), true));
        assert_eq!(timer.remaining(), Duration::from_secs(3));
        // Next queued or newly finished download arrives: countdown starts over at 15 s.
        timer.sync_completion("b", base + Duration::from_secs(12));
        assert_eq!(timer.remaining(), Duration::from_secs(15));
        assert!(!timer.tick(base + Duration::from_secs(26), true));
        assert!(timer.tick(base + Duration::from_secs(27), true));
    }

    #[test]
    fn disabled_auto_hide_never_dismisses_and_keeps_the_full_delay() {
        let base = Instant::now();
        let mut timer = CompletionAutoHide::new();
        timer.sync_completion("a", base);
        assert!(!timer.tick(base + Duration::from_secs(60), false));
        assert_eq!(timer.remaining(), Duration::from_secs(15));
        assert!(!timer.tick(base + Duration::from_secs(120), false));
        assert_eq!(timer.remaining(), Duration::from_secs(15));
        // Re-enabling starts counting from the next tick, not from the disabled period.
        assert!(!timer.tick(base + Duration::from_millis(120_200), true));
        assert!(!timer.tick(base + Duration::from_secs(134), true));
        assert!(timer.tick(base + Duration::from_secs(135), true));
    }

    fn completion(id: &str, filename: &str, save_dir: &str) -> CompletionPopupData {
        CompletionPopupData {
            id: id.into(),
            filename: filename.into(),
            save_dir: PathBuf::from(save_dir),
            size_bytes: 1_024,
            duration_secs: 2,
            avg_speed_bps: 512,
        }
    }

    #[test]
    fn pointer_hover_uses_win32_hit_test_when_a_window_exists() {
        use super::effective_hovered;
        // A stale gpui hover must not keep the countdown paused once the cursor left.
        assert!(!effective_hovered(Some(42), true, |h| {
            assert_eq!(h, 42);
            false
        }));
        assert!(effective_hovered(Some(42), false, |_| true));
        // Without a platform window (non-Windows) the gpui hover flag is the fallback.
        assert!(effective_hovered(None, true, |_| false));
        assert!(!effective_hovered(None, false, |_| true));
    }

    #[test]
    fn completion_auto_hide_defaults_on_including_legacy_settings() {
        use magicdown_protocol::AppSettings;
        assert!(AppSettings::default().completion_popup_auto_hide);
        let mut json = serde_json::to_value(AppSettings::default()).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("completion_popup_auto_hide");
        let legacy: AppSettings = serde_json::from_value(json).unwrap();
        assert!(legacy.completion_popup_auto_hide);
    }

    #[test]
    fn completion_height_grows_for_wrapped_text_and_stays_inside_the_work_area() {
        let mut st = AppState::default();
        st.settings.locale = LocaleMode::En;
        st.enqueue_completion(completion("short", "short.zip", r"C:\Downloads"));
        let base = desired_height(&st);
        assert_eq!(base, COMPLETION_POPUP_SIZE.1);

        let mut long = AppState::default();
        long.settings.locale = LocaleMode::En;
        long.enqueue_completion(completion(
            "long",
            &"A_very_long_file_name_that_wraps_over_several_lines_".repeat(4),
            r"C:\Users\You\Downloads\a_very_long_directory_path_that_also_needs_to_wrap_on_the_card",
        ));
        let tall = desired_height(&long);
        assert!(
            tall >= base + 2.0 * 18.0,
            "wrapped completion text must grow the card ({base} -> {tall})"
        );
        // A work area shorter than the wrapped card caps it and keeps the bottom edge inside.
        let small = [MonitorArea {
            index: 0,
            bounds: Rect::new(0.0, 0.0, 1920.0, 140.0),
            work: Rect::new(0.0, 0.0, 1920.0, 120.0),
            scale: 1.0,
            primary: true,
        }];
        let (_, rect) =
            corner_popup_rect((COMPLETION_POPUP_SIZE.0, tall), None, &small).unwrap();
        assert_eq!(rect.h, 120.0);
        assert_eq!(rect.y, 0.0);
        assert!(rect.bottom() <= 120.0);
    }

    #[test]
    fn dropped_view_breaks_the_auto_hide_task() {
        assert_eq!(
            auto_hide_loop_action(Err(())),
            AutoHideLoopAction::Exit,
            "an update error means the view was dropped; the task must end, not park"
        );
        assert_eq!(
            auto_hide_loop_action(Ok(false)),
            AutoHideLoopAction::WaitForChange
        );
        assert_eq!(auto_hide_loop_action(Ok(true)), AutoHideLoopAction::Tick);
    }
}

#[cfg(test)]
mod tab_tests {
    #[test]
    fn completion_order() {
        let order = [
            super::C_COPY_PATH_TAB,
            super::C_DONT_SHOW_TAB,
            super::C_FOOTER_COPY_TAB,
            super::C_OPEN_FOLDER_TAB,
            super::C_OPEN_FILE_TAB,
            super::C_CLOSE_TAB,
        ];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
    }
}

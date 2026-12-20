use crate::i18n::{Locale, TextKey, tr};
use crate::icons::AppIcon;
use crate::state::AppState;
use crate::text_metrics::{BODY_STRONG_ADVANCE, MONO_ADVANCE, wrapped_lines};
use crate::theme::{
    AppPalette, FONT_MONO, FONT_UI, TypographyExt, format_bytes, format_eta, format_percent,
    format_speed, progress_fraction,
};
use crate::views::popup_header::{
    CloseFn, POPUP_HEADER_HEIGHT, PopupHeader, handle_popup_key,
};
use gpui::*;
use gpui_component::scroll::{Scrollbar, ScrollbarShow};
use magicdown_protocol::DownloadStatus;
use std::rc::Rc;

/// Fixed width of the floating card; the height is derived from the wrapped row content so the
/// window always hugs its content (no empty strip under the last subline).
const HEADER_HEIGHT: f32 = POPUP_HEADER_HEIGHT;
const BODY_PADDING_TOP: f32 = 12.0;
const BODY_PADDING_BOTTOM: f32 = 14.0;
const BODY_PADDING_X: f32 = 16.0;
const ROW_GAP: f32 = 8.0;
const ROW_INNER_GAP: f32 = 6.0;
const BAR_HEIGHT: f32 = 6.0;
const FRAME: f32 = 2.0;
const NAME_LINE_HEIGHT: f32 = 18.0;
const MONO_LINE_HEIGHT: f32 = 18.0;
const PERCENT_GAP: f32 = 8.0;

/// Width of the floating card.
pub const POPUP_WIDTH: f32 = 520.0;

/// Inner row width: card width minus both body paddings and the 1 px frame on each side.
const ROW_INNER_WIDTH: f32 = POPUP_WIDTH - 2.0 * BODY_PADDING_X - FRAME;

fn row_height(name_lines: usize, subline_lines: usize) -> f32 {
    name_lines as f32 * NAME_LINE_HEIGHT
        + ROW_INNER_GAP
        + BAR_HEIGHT
        + ROW_INNER_GAP
        + subline_lines as f32 * MONO_LINE_HEIGHT
}

fn progress_subline(
    speed_bps: u64,
    eta_secs: Option<u64>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    loc: Locale,
) -> String {
    let speed = format_speed(speed_bps);
    let eta_line = match eta_secs {
        Some(secs) => format!(
            "{} · {} {}",
            speed,
            format_eta(Some(secs), loc),
            tr(loc, TextKey::PopupsLeft)
        ),
        None => speed,
    };
    format!(
        "{} · {} / {}",
        eta_line,
        format_bytes(downloaded_bytes),
        total_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "—".to_string())
    )
}

fn wrapped_row_height(row: &magicdown_protocol::DownloadSnapshot, loc: Locale) -> f32 {
    let percent = format_percent(row.downloaded_bytes, row.total_bytes, false);
    let percent_width = percent.chars().count() as f32 * MONO_ADVANCE;
    let name_width = (ROW_INNER_WIDTH - percent_width - PERCENT_GAP).max(120.0);
    let name_lines = wrapped_lines(&row.filename, name_width, BODY_STRONG_ADVANCE);
    let subline = progress_subline(
        row.speed_bps,
        row.eta_secs,
        row.downloaded_bytes,
        row.total_bytes,
        loc,
    );
    let subline_lines = wrapped_lines(&subline, ROW_INNER_WIDTH, MONO_ADVANCE);
    row_height(name_lines, subline_lines)
}

/// Inputs that determine the card height. The subline/percent text changes every 5 Hz tick,
/// but its wrapped line count (monospace) only changes when its character count or the
/// filename changes; keying the height memo on those stable inputs avoids re-measuring and
/// re-wrapping every tick.
pub fn height_signature(state: &AppState) -> Vec<(String, usize, usize)> {
    let loc = state.locale();
    let mut active: Vec<&magicdown_protocol::DownloadSnapshot> = state
        .downloads()
        .iter()
        .filter(|d| {
            matches!(
                d.status,
                DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
            )
        })
        .map(|d| d.as_ref())
        .collect();
    active.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    active.truncate(3);
    active
        .into_iter()
        .map(|row| {
            let percent = format_percent(row.downloaded_bytes, row.total_bytes, false);
            let subline = progress_subline(
                row.speed_bps,
                row.eta_secs,
                row.downloaded_bytes,
                row.total_bytes,
                loc,
            );
            (
                row.filename.clone(),
                percent.chars().count(),
                subline.chars().count(),
            )
        })
        .collect()
}

/// Raw content height for the progress card: wraps every filename and subline, counted the same
/// way as the rendered rows. The caller clamps it to the monitor work area, after which the body
/// scrolls; tests cover both the wrapped growth and the work-area cap.
pub fn desired_height(state: &AppState) -> f32 {
    let loc = state.locale();
    let mut active: Vec<&magicdown_protocol::DownloadSnapshot> = state
        .downloads()
        .iter()
        .filter(|d| {
            matches!(
                d.status,
                DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
            )
        })
        .map(|d| d.as_ref())
        .collect();
    // Newest activity first, capped at three rows like the reference card.
    active.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    active.truncate(3);
    let rows_height = if active.is_empty() {
        row_height(1, 1)
    } else {
        active
            .iter()
            .map(|row| wrapped_row_height(row, loc))
            .sum::<f32>()
            + (active.len().saturating_sub(1)) as f32 * ROW_GAP
    };
    FRAME + HEADER_HEIGHT + BODY_PADDING_TOP + BODY_PADDING_BOTTOM + rows_height
}

/// Floating, always-on-top progress card (window `B`). Renders straight from `AppState`, which is
/// fed by daemon `ProgressBatch` / `StatusChanged` events — no polling of its own.
///
/// The window is non-activating so it never steals focus when it appears; clicking the card
/// activates it on purpose, after which `Esc` dismisses it and `Tab` reaches the close button.
pub struct ProgressPopupView {
    state: Entity<AppState>,
    focus_handle: FocusHandle,
    close_focus: FocusHandle,
    body_scroll: ScrollHandle,
    _observe: Subscription,
}

impl ProgressPopupView {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&state, |_, _, cx| cx.notify());
        Self {
            state,
            focus_handle: cx.focus_handle(),
            close_focus: cx.focus_handle(),
            body_scroll: ScrollHandle::new(),
            _observe: observe,
        }
    }

    /// Hides the card for this run and closes the window. Position is not persisted: the card
    /// is pinned to the work-area bottom-right corner of the owning monitor on every open.
    fn close_fn(&self) -> CloseFn {
        let state = self.state.clone();
        Rc::new(move |window: &mut Window, cx: &mut App| {
            dismiss(&state, cx);
            window.remove_window();
        })
    }
}

/// Close path shared by the card's close button and a Win32-initiated close (Alt+F4, which
/// reaches this activating card as `WM_CLOSE`): hide it for the rest of this run. The window
/// itself is closed by the caller.
pub fn dismiss(state: &Entity<AppState>, cx: &mut App) {
    state.update(cx, |s, cx| {
        s.progress_popup_dismissed = true;
        cx.notify();
    });
}

impl Render for ProgressPopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let st = self.state.read(cx);
        let loc = st.locale();
        let palette = AppPalette::resolve(st.settings.theme, window.appearance());
        let speed = format_speed(st.global_speed_bps);
        let active_count = st.active_count;
        let animation_phase = st.animation_phase;
        let mut rows: Vec<DownloadRow> = st
            .downloads()
            .iter()
            .filter(|d| {
                matches!(
                    d.status,
                    DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
                )
            })
            .map(|d| {
                let percent = format_percent(d.downloaded_bytes, d.total_bytes, false);
                DownloadRow {
                    filename: d.filename.clone(),
                    fraction: progress_fraction(d.downloaded_bytes, d.total_bytes),
                    percent,
                    subline: progress_subline(
                        d.speed_bps,
                        d.eta_secs,
                        d.downloaded_bytes,
                        d.total_bytes,
                        loc,
                    ),
                    updated_at_ms: d.updated_at_ms,
                }
            })
            .collect();
        // Newest activity first, capped at three rows like the reference card.
        rows.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        rows.truncate(3);

        let on_close = self.close_fn();
        let on_key_close = on_close.clone();
        let header = PopupHeader {
            id: "progress-popup-header",
            icon: AppIcon::ArrowDown,
            tile_fg: palette.accent_text,
            tile_bg: palette.accent_soft,
            title: format!("{active_count} {}", tr(loc, TextKey::PopupsInProgress)).into(),
            subtitle: Some(speed.into()),
            close_label: tr(loc, TextKey::PopupClose),
            close_focus: self.close_focus.clone(),
            close_tab_index: crate::views::popup_header::CLOSE_TAB_INDEX,
            on_close,
        }
        .render(palette, window);

        // One surface: the card fills the whole (transparent, frameless) window, so the window's
        // border radius is the card's radius — no second outline, no offset frame.
        div()
            .id("progress-popup")
            .size_full()
            .font_family(FONT_UI)
            .track_focus(&self.focus_handle)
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
                    .size_full()
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(header)
                    // Scroll container: normally the window is sized to the wrapped content,
                    // and if the work area caps it the body scrolls instead of dropping rows.
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(
                                div()
                                    .id("progress-popup-body")
                                    .size_full()
                                    .track_scroll(&self.body_scroll)
                                    .overflow_y_scroll()
                                    .px(px(BODY_PADDING_X))
                                    .pt(px(BODY_PADDING_TOP))
                                    .pb(px(BODY_PADDING_BOTTOM))
                                    .flex()
                                    .flex_col()
                                    .gap(px(ROW_GAP))
                                    .children(rows.into_iter().map(|row| {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(ROW_INNER_GAP))
                                    .child(
                                        div()
                                            .flex()
                                            .items_start()
                                            .justify_between()
                                            .gap(px(PERCENT_GAP))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .whitespace_normal()
                                                    .type_body_strong()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(palette.text)
                                                    .child(row.filename),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .type_body()
                                                    .font_family(FONT_MONO)
                                                    .text_color(palette.readable_secondary())
                                                    .child(row.percent),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .relative()
                                            .h(px(BAR_HEIGHT))
                                            .w_full()
                                            .rounded_full()
                                            .bg(palette.track)
                                            .overflow_hidden()
                                            .child(match row.fraction {
                                                Some(fraction) => div()
                                                    .h(px(BAR_HEIGHT))
                                                    .rounded_full()
                                                    .bg(palette.accent)
                                                    .w(relative(fraction))
                                                    .into_any_element(),
                                                // Unknown total: moving indeterminate sweep.
                                                None => {
                                                    caveat_indeterminate(palette.accent, animation_phase)
                                                }
                                            }),
                                    )
                                    .child(
                                        div()
                                            .whitespace_normal()
                                            .type_body()
                                            .font_family(FONT_MONO)
                                            .text_color(palette.readable_secondary())
                                            .child(row.subline),
                                    )
                            })),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .child(
                                        Scrollbar::vertical(&self.body_scroll)
                                            .id("progress-popup-scrollbar")
                                            .scrollbar_show(ScrollbarShow::Always),
                                    ),
                            ),
                    ),
            )
    }
}

fn caveat_indeterminate(color: Hsla, phase: u32) -> AnyElement {
    crate::views::indeterminate_fill(color, phase).into_any_element()
}

struct DownloadRow {
    filename: String,
    fraction: Option<f32>,
    percent: String,
    subline: String,
    updated_at_ms: i64,
}

#[cfg(test)]
mod tests {
    // Explicit imports: a glob would pull in the GPUI element builder surface and make rustc
    // exhaust its recursion budget on `#[test]`.
    use super::{NAME_LINE_HEIGHT, POPUP_WIDTH, desired_height, height_signature};
    use crate::placement::{MonitorArea, POPUP_MARGIN, Rect, corner_popup_rect};
    use crate::state::AppState;
    use magicdown_protocol::{
        DownloadCategory, DownloadSnapshot, DownloadStatus, DownloadTaskKind,
    };
    use std::path::PathBuf;

    fn download(id: &str, filename: &str, updated_at_ms: i64) -> DownloadSnapshot {
        DownloadSnapshot {
            id: id.into(),
            url: "https://example.com/file".into(),
            filename: filename.into(),
            save_dir: PathBuf::from(r"C:\Downloads"),
            category: DownloadCategory::Other,
            task_kind: DownloadTaskKind::Http,
            status: DownloadStatus::Downloading,
            total_bytes: Some(10_000_000),
            downloaded_bytes: 5_000_000,
            allocating_bytes: None,
            speed_bps: 1_000_000,
            eta_secs: Some(5),
            supports_range: true,
            connections: 8,
            connections_effective: 8,
            connections_clamped_by_host_cap: false,
            segments: Vec::new(),
            error: None,
            expected_sha256: None,
            actual_sha256: None,
            queue_id: "main".into(),
            client_profile: None,
            note: None,
            created_at_ms: 0,
            updated_at_ms,
        }
    }

    #[test]
    fn progress_card_height_grows_for_a_wrapped_filename_and_subline() {
        let short = AppState::default();
        let mut long = AppState::default();
        long.push_download(download(
            "dl-1",
            "A_very_long_descriptive_archive_filename_for_testing_the_capture_confirmation_modal_2026-12-18.zip",
            10,
        ));
        let h_short = desired_height(&short);
        let h_long = desired_height(&long);
        assert!(
            h_long >= h_short + NAME_LINE_HEIGHT,
            "wrapped filename must add a line to the card height ({h_short} -> {h_long})"
        );
        // Three long rows keep growing upward but stay bounded by the work area.
        let mut three = AppState::default();
        for i in 0..3 {
            three.push_download(download(
                &format!("dl-{i}"),
                &"a_very_long_file_name_that_needs_multiple_wrapped_lines_".repeat(3),
                i,
            ));
        }
        let monitors = vec![MonitorArea {
            index: 0,
            bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            work: Rect::new(0.0, 0.0, 1920.0, 1032.0),
            scale: 1.0,
            primary: true,
        }];
        let raw_h = desired_height(&three).max(desired_height(&long));
        let (_, rect) = corner_popup_rect((POPUP_WIDTH, raw_h), None, &monitors).unwrap();
        assert!(rect.h <= 1032.0);
        assert_eq!(rect.bottom(), 1032.0 - POPUP_MARGIN);
    }

    #[test]
    fn height_signature_tracks_wrap_inputs_not_digit_sized_progress_changes() {
        use magicdown_protocol::{DaemonEvent, DownloadProgressTick};
        let mut st = AppState::default();
        let mut row = download("dl-1", "file.bin", 10);
        row.downloaded_bytes = 2_000_000;
        row.total_bytes = Some(10_000_000);
        row.speed_bps = 2_000_000;
        row.eta_secs = Some(4);
        st.push_download(row);
        let sig = height_signature(&st);
        let height = desired_height(&st);

        // Every formatted field changes value but keeps its character count.
        st.apply_event(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: "dl-1".into(),
                downloaded_bytes: 3_200_000,
                total_bytes: Some(10_000_000),
                speed_bps: 3_000_000,
                eta_secs: Some(2),
                segments: Vec::new(),
            }],
            global_speed_bps: 3_000_000,
        });
        assert_eq!(
            height_signature(&st),
            sig,
            "same-length progress text must hit the height memo"
        );
        assert_eq!(desired_height(&st), height);

        // A wrap-affecting change (wider total text) misses the memo.
        st.apply_event(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: "dl-1".into(),
                downloaded_bytes: 3_200_000,
                total_bytes: Some(50_000_000_000),
                speed_bps: 3_000_000,
                eta_secs: Some(2),
                segments: Vec::new(),
            }],
            global_speed_bps: 3_000_000,
        });
        assert_ne!(height_signature(&st), sig);
    }
}

use crate::a11y::ControlExt;
use crate::i18n::{TextKey, tr};
use crate::icons::{AppIcon, app_icon};
use crate::state::AppState;
use crate::theme::{AppPalette, FONT_MONO, TypographyExt, format_speed};
use gpui::*;

/// 28px bottom status bar: the single home of global speed, active/queued counts, the speed
/// limit, the bridge port and the connection pill. The sidebar chart card keeps only the live
/// speed and peak; the sidebar footer no longer repeats the connection state.
pub fn render_status_bar(
    state: &Entity<AppState>,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st = state.read(cx);
    let loc = st.locale();
    let speed = format_speed(st.global_speed_bps);
    let active = st.active_count;
    let queued = st.queued_count();
    let connected = st.connected;
    let limit_text = match st.settings.global_speed_limit_bps {
        Some(bps) if bps > 0 => format!(
            "{} {}",
            tr(loc, TextKey::SpeedLimitPrefix),
            format_speed(bps)
        ),
        _ => tr(loc, TextKey::LimitOff).to_string(),
    };
    let port_text = st
        .bridge_info
        .as_ref()
        .map(|b| tr(loc, TextKey::BridgePortFormat).replace("{}", &b.port.to_string()))
        .unwrap_or_else(|| tr(loc, TextKey::BridgeOffline).to_string());

    let summary = format!(
        "{speed} · {active} {} · {queued} {} · {limit_text} · {port_text} · {}",
        tr(loc, TextKey::ActiveSuffix),
        tr(loc, TextKey::QueuedSuffix),
        tr(
            loc,
            if connected {
                TextKey::IntegrationOk
            } else {
                TextKey::DaemonOffline
            }
        )
    );
    div()
        .a11y(
            state,
            cx,
            loc,
            palette,
            "status-bar",
            !st.modal_open(),
            move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(summary.clone())),
        )
        .h(px(28.))
        .w_full()
        .px_3()
        .bg(palette.sidebar)
        .border_t_1()
        .border_color(palette.border)
        .flex()
        .items_center()
        .justify_between()
        .font_family(FONT_MONO)
        .type_caption()
        .text_color(palette.readable_secondary())
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_color(palette.accent_text)
                        .font_weight(FontWeight::MEDIUM)
                        .child(app_icon(AppIcon::ArrowDown, 12.0, palette.accent_text))
                        .child(speed),
                )
                .child(format!("{active} {}", tr(loc, TextKey::ActiveSuffix)))
                .child("·")
                .child(format!("{queued} {}", tr(loc, TextKey::QueuedSuffix))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(limit_text)
                .child("·")
                .child(port_text)
                .child("·")
                .child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(if connected {
                            palette.ok_soft
                        } else {
                            palette.surface
                        })
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_color(if connected {
                            palette.ok_text
                        } else {
                            palette.danger
                        })
                        .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(if connected {
                            palette.ok
                        } else {
                            palette.danger
                        }))
                        .child(if connected {
                            tr(loc, TextKey::IntegrationOk)
                        } else {
                            tr(loc, TextKey::DaemonOffline)
                        }),
                ),
        )
}

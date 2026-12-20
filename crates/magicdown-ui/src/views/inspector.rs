use crate::a11y::{ControlExt, Surface};
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, ICON_SM, app_icon};
use crate::state::{AppState, InspectorTab, Sha256VerifyState};
use crate::theme::{
    AppPalette, FONT_MONO, TypographyExt, format_bytes, format_percent, format_speed,
    prism_segment_color,
};
use crate::views::sidebar::render_speed_area_chart;
use crate::views::truncate_chars;
use gpui::*;
use gpui_component::tooltip::Tooltip;
use magicdown_protocol::{
    DownloadStatus, SUPPORTED_CLIENT_PROFILES, SegmentProgress, SegmentState,
};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::process::Command;

/// Prism-inspired 3-tab bottom inspector (`Connections | Speed | Info`)
/// featuring the multi-hue rainbow File Map and 2-column per-segment progress breakdown.
pub fn render_inspector(
    state: &Entity<AppState>,
    palette: AppPalette,
    background_tab: bool,
    cx: &App,
) -> Option<impl IntoElement> {
    let st = state.read(cx);
    if !st.show_inspector {
        return None;
    }
    let loc = st.locale();
    let st_close_empty = state.clone();
    let Some(selected_id) = st.selected_id.as_ref() else {
        return Some(
            div()
                .h(px(120.))
                .w_full()
                .bg(palette.bg)
                .border_t_1()
                .border_color(palette.border)
                .px_5()
                .py_3()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .type_body()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.readable_secondary())
                                .child(tr(loc, TextKey::Inspector)),
                        )
                        .child(
                            div()
                                .p_1()
                                .rounded_md()
                                .hover(move |s| s.bg(palette.surface_hover))
                                .a11y(
                                    state,
                                    cx,
                                    loc,
                                    palette,
                                    "insp-collapse-empty",
                                    background_tab,
                                    move |_, cx| {
                                        st_close_empty.update(cx, |s, cx| {
                                            s.show_inspector = false;
                                            cx.notify();
                                        });
                                    },
                                )
                                .child(app_icon(AppIcon::ChevronDown, ICON_SM, palette.text_muted)),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(tr(loc, TextKey::SelectDownloadHint)),
                )
                .into_any_element(),
        );
    };
    let dl: std::sync::Arc<_> = st.downloads().iter().find(|d| &d.id == selected_id)?.clone();
    let details = st.selected_details.as_deref();
    let active_tab = st.inspector_tab;
    let history: std::sync::Arc<Vec<u64>> = st.speed_history.clone();
    let verify_state = st.sha256_verify.get(&dl.id).cloned();

    let st_close = state.clone();
    let save_dir = dl.save_dir.clone();
    let st_edit = state.clone();
    let edit_id = dl.id.clone();
    let editable = matches!(
        dl.status,
        DownloadStatus::Queued
            | DownloadStatus::Downloading
            | DownloadStatus::Probing
            | DownloadStatus::Merging
            | DownloadStatus::Paused
            | DownloadStatus::Failed
    );
    let active_profile = dl
        .client_profile
        .clone()
        .unwrap_or_else(|| st.settings.default_client_profile.clone());
    let st_profile = state.clone();
    let profile_dl_id = dl.id.clone();
    let current_profile = active_profile.clone();
    let next_profile = {
        let idx = SUPPORTED_CLIENT_PROFILES
            .iter()
            .position(|p| *p == current_profile)
            .unwrap_or(0);
        SUPPORTED_CLIENT_PROFILES
            .get((idx + 1) % SUPPORTED_CLIENT_PROFILES.len())
            .map(|p| p.to_string())
    };
    let edit_url = dl.url.clone();
    let extra_headers = details
        .map(|d| {
            d.redacted_headers
                .iter()
                .filter(|(k, _)| {
                    let k = k.to_ascii_lowercase();
                    k != "user-agent" && k != "referer" && k != "cookie"
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<std::collections::BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let edit_headers = magicdown_protocol::header_text_from_map(&extra_headers);
    let edit_user_agent = details
        .as_ref()
        .and_then(|d| d.user_agent.clone())
        .unwrap_or_default();
    let edit_referrer = details
        .as_ref()
        .and_then(|d| d.referrer.clone())
        .unwrap_or_default();
    let edit_details_ready = details.is_some();

    let tabs = [
        (
            "connections",
            tr(loc, TextKey::TabConnections),
            InspectorTab::Connections,
        ),
        ("speed", tr(loc, TextKey::TabSpeed), InspectorTab::Speed),
        ("info", tr(loc, TextKey::TabInfo), InspectorTab::Info),
    ];

    let mut tab_bar = div().flex_shrink_0().flex().items_center().gap_4();
    for (tab_index, (slug, label, tab)) in tabs.into_iter().enumerate() {
        let is_active = active_tab == tab;
        let st_t = state.clone();
        tab_bar = tab_bar.child(
            div()
                .pb_2()
                .border_b_2()
                .border_color(if is_active {
                    palette.accent
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .type_body()
                .font_weight(if is_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if is_active {
                    palette.text
                } else {
                    palette.text_muted
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("insp-tab-{slug}")),
                    label.into(),
                    Surface::Inspector.base() + tab_index as isize * 10,
                    background_tab,
                    move |_, cx| {
                        st_t.update(cx, |s, cx| {
                            s.inspector_tab = tab;
                            cx.notify();
                        });
                    },
                )
                .child(label),
        );
    }

    let tab_body = match active_tab {
        InspectorTab::Connections => {
            render_connections_tab(&dl.segments, dl.total_bytes, loc, palette).into_any_element()
        }
        InspectorTab::Speed => {
            render_speed_tab(history, dl.speed_bps, st.peak_speed_bps, loc, palette)
                .into_any_element()
        }
        InspectorTab::Info => render_info_tab(
            state,
            &dl,
            details,
            verify_state,
            loc,
            palette,
            background_tab,
            cx,
        )
        .into_any_element(),
    };

    let seg_count = dl.segments.len().max(dl.connections as usize).max(1);

    Some(
        div()
            .h(px(230.))
            .w_full()
            .bg(palette.bg)
            .border_t_1()
            .border_color(palette.border)
            .px_5()
            .pt_2p5()
            .pb_2()
            .flex()
            .flex_col()
            .gap_2()
            // Tab bar header + selected filename & conn badge
            .child(
                div()
                    .border_b_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tab_bar)
                    .child(
                        div()
                            .pb_1p5()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("insp-selected-filename")
                                    .flex_shrink()
                                    .min_w_0()
                                    .max_w(px(260.))
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .truncate()
                                    .tooltip({
                                        let tip = dl.filename.clone();
                                        move |window, cx| {
                                            Tooltip::new(tip.clone()).build(window, cx)
                                        }
                                    })
                                    .child(dl.filename.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(palette.accent_soft)
                                    .type_body()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.accent_text)
                                    .child(format!("{seg_count} conn")),
                            )
                            .child(
                                div()
                                    // Minimum 24 px height for the pointer target.
                                    .flex_shrink_0()
                                    .h(px(24.))
                                    .px_2()
                                    .rounded_md()
                                    .bg(palette.surface)
                                    .border_1()
                                    .border_color(palette.border)
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .flex()
                                    .items_center()
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "insp-profile",
                                        background_tab,
                                        move |_, cx| {
                                            if let Some(next) = &next_profile {
                                                st_profile.update(cx, |s, cx| {
                                                    if let Some(index) =
                                                        s.download_index(&profile_dl_id)
                                                    {
                                                        let mut snapshot =
                                                            (*s.downloads()[index]).clone();
                                                        snapshot.client_profile =
                                                            Some(next.clone());
                                                        s.replace_download(index, snapshot);
                                                    }
                                                    cx.notify();
                                                });
                                                // Persist through the trusted edit path.
                                                crate::views::inspector::send_profile_update(
                                                    &st_profile,
                                                    &profile_dl_id,
                                                    next.clone(),
                                                    cx,
                                                );
                                            }
                                        },
                                    )
                                    .child(format!("{active_profile}")),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .h(px(24.))
                                    .px_2()
                                    .rounded_md()
                                    .bg(palette.surface)
                                    .border_1()
                                    .border_color(palette.border)
                                    .type_body()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.readable_secondary())
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .flex()
                                    .items_center()
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "insp-edit",
                                        background_tab,
                                        move |_, cx| {
                                            st_edit.update(cx, |s, cx| {
                                                if !editable {
                                                    let loc2 = s.locale();
                                                    s.push_toast(
                                                        tr(loc2, TextKey::EditUnsupportedState)
                                                            .to_string(),
                                                    );
                                                    cx.notify();
                                                    return;
                                                }
                                                s.show_edit_modal = true;
                                                s.edit_id = Some(edit_id.clone());
                                                s.edit_url = edit_url.clone();
                                                s.edit_headers = edit_headers.clone();
                                                s.edit_user_agent = edit_user_agent.clone();
                                                s.edit_referrer = edit_referrer.clone();
                                                s.edit_cookies = String::new();
                                                s.edit_clear_cookies = false;
                                                s.edit_clear_headers = false;
                                                s.edit_details_ready = edit_details_ready;
                                                s.edit_details_requested = false;
                                                s.edit_reset_progress = false;
                                                s.edit_error = None;
                                                s.edit_confirm = None;
                                                s.edit_prefill_pending = true;
                                                cx.notify();
                                            });
                                        },
                                    )
                                    .child(tr(loc, TextKey::EditAction)),
                            )
                            .child(
                                div()
                                    .p_1()
                                    .rounded_md()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "insp-open-folder",
                                        background_tab,
                                        move |_, _| {
                                            let _ = Command::new("explorer").arg(&save_dir).spawn();
                                        },
                                    )
                                    .child(app_icon(
                                        AppIcon::ExternalLink,
                                        13.0,
                                        palette.text_muted,
                                    )),
                            )
                            .child(
                                div()
                                    .p_1()
                                    .rounded_md()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "insp-collapse",
                                        background_tab,
                                        move |_, cx| {
                                            st_close.update(cx, |s, cx| {
                                                s.show_inspector = false;
                                                cx.notify();
                                            });
                                        },
                                    )
                                    .child(app_icon(
                                        AppIcon::ChevronDown,
                                        ICON_SM,
                                        palette.text_muted,
                                    )),
                            ),
                    ),
            )
            .child(div().flex_1().min_h_0().overflow_hidden().child(tab_body))
            .into_any_element(),
    )
}

fn render_connections_tab(
    segments: &[SegmentProgress],
    total_bytes: Option<u64>,
    loc: Locale,
    palette: AppPalette,
) -> impl IntoElement {
    let seg_count = segments.len();
    let segs_owned = segments.to_vec();

    // 2-column grid of per-segment bars (up to 12 visible cleanly without overflow)
    let mut left_col = div().flex_1().flex().flex_col().gap_1p5();
    let mut right_col = div().flex_1().flex().flex_col().gap_1p5();

    for (i, seg) in segments.iter().take(12).enumerate() {
        let color = prism_segment_color(seg.index, palette);
        let seg_len = seg.end.saturating_sub(seg.start) + 1;
        let ratio = if seg.state == SegmentState::Done {
            1.0
        } else if seg_len > 0 {
            (seg.downloaded as f32 / seg_len as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let range_label = format!("{}–{}", format_bytes(seg.start), format_bytes(seg.end));
        let range_tip = range_label.clone();
        let pct_label = format_percent(
            seg.downloaded,
            Some(seg_len),
            seg.state == SegmentState::Done,
        );

        let row = div()
            .flex()
            .items_center()
            .gap_2p5()
            .font_family(FONT_MONO)
            .type_body()
            .child(
                div()
                    .w(px(20.))
                    .text_color(palette.readable_secondary())
                    .child(format!("{:02}", seg.index + 1)),
            )
            .child(
                div()
                    .flex_1()
                    .h(px(6.))
                    .rounded_full()
                    .bg(palette.track)
                    .overflow_hidden()
                    .child(div().h_full().rounded_full().bg(color).w(relative(ratio))),
            )
            .child(
                div()
                    .id(SharedString::from(format!("seg-range-{}", seg.index)))
                    .w(px(142.))
                    .flex_shrink_0()
                    .text_right()
                    .truncate()
                    .text_color(palette.readable_secondary())
                    .tooltip(move |window, cx| Tooltip::new(range_tip.clone()).build(window, cx))
                    .child(range_label),
            )
            .child(
                div()
                    .w(px(48.))
                    .text_right()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.readable_secondary())
                    .child(pct_label),
            );

        if i % 2 == 0 {
            left_col = left_col.child(row);
        } else {
            right_col = right_col.child(row);
        }
    }

    div()
        .flex()
        .flex_col()
        .gap_2p5()
        // Unified rainbow File Map bar
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(tr(loc, TextKey::FileMapLabel)),
                )
                .child(
                    div()
                        .flex_1()
                        .child(render_rainbow_file_map(segs_owned, palette)),
                )
                .child(
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(if seg_count > 0 {
                            format!("{seg_count} {}", tr(loc, TextKey::SegmentsSuffix))
                        } else {
                            total_bytes
                                .map(|b| {
                                    format!(
                                        "{} ({})",
                                        tr(loc, TextKey::SingleStreamLabel),
                                        format_bytes(b)
                                    )
                                })
                                .unwrap_or_else(|| tr(loc, TextKey::SingleStreamLabel).into())
                        }),
                ),
        )
        // 2-column segment breakdown
        .child(if seg_count == 0 {
            div()
                .pt_2()
                .type_body()
                .text_color(palette.readable_secondary())
                .child(tr(loc, TextKey::SegmentMapHint))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .gap_6()
                        .min_h_0()
                        .child(left_col)
                        .child(right_col),
                )
                .children((seg_count > 12).then(|| {
                    div()
                        .type_caption()
                        .text_color(palette.readable_secondary())
                        .child(format!(
                            "+{} {}",
                            seg_count - 12,
                            tr(loc, TextKey::MoreSegmentsSuffix)
                        ))
                }))
                .into_any_element()
        })
}

/// Full-width multi-hue Prism File Map painted in a single GPU canvas pass.
fn render_rainbow_file_map(
    segments: Vec<SegmentProgress>,
    palette: AppPalette,
) -> impl IntoElement {
    canvas(
        move |_bounds, _window, _cx| segments.clone(),
        move |bounds, segs, window, _cx| {
            let total_w: f32 = bounds.size.width.into();
            let h: f32 = bounds.size.height.into();
            if segs.is_empty() {
                window.paint_quad(fill(bounds, palette.track));
                return;
            }
            let count = segs.len();
            let gap = if count > 1 { 2.5 } else { 0.0 };
            let seg_w = ((total_w - gap * (count as f32 - 1.0)) / count as f32).max(2.0);

            for (i, seg) in segs.iter().enumerate() {
                let x = bounds.origin.x + px(i as f32 * (seg_w + gap));
                window.paint_quad(fill(
                    Bounds::new(point(x, bounds.origin.y), size(px(seg_w), px(h))),
                    palette.track,
                ));

                let seg_len = seg.end.saturating_sub(seg.start) + 1;
                let ratio = if seg.state == SegmentState::Done {
                    1.0
                } else if seg_len > 0 {
                    (seg.downloaded as f32 / seg_len as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                if ratio > 0.0 {
                    let color = if seg.state == SegmentState::Failed {
                        palette.danger
                    } else {
                        prism_segment_color(seg.index, palette)
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(x, bounds.origin.y), size(px(seg_w * ratio), px(h))),
                        color,
                    ));
                }
            }
        },
    )
    .w_full()
    .h(px(6.))
}

fn render_speed_tab(
    history: std::sync::Arc<Vec<u64>>,
    current_bps: u64,
    peak_bps: u64,
    loc: Locale,
    palette: AppPalette,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_6()
                .type_body()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .text_color(palette.readable_secondary())
                                .child(tr(loc, TextKey::CurrentSpeedLabel)),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.accent_text)
                                .child(format_speed(current_bps)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .text_color(palette.readable_secondary())
                                .child(tr(loc, TextKey::SessionPeakLabel)),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text)
                                .child(format_speed(peak_bps)),
                        ),
                ),
        )
        .child(
            div()
                .p_2()
                .rounded_lg()
                .bg(palette.surface)
                .border_1()
                .border_color(palette.border)
                .child(render_speed_area_chart(history, palette, px(115.))),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_info_tab(
    state: &Entity<AppState>,
    dl: &magicdown_protocol::DownloadSnapshot,
    details: Option<&magicdown_protocol::DownloadDetails>,
    verify_state: Option<Sha256VerifyState>,
    loc: Locale,
    palette: AppPalette,
    background_tab: bool,
    cx: &App,
) -> impl IntoElement {
    let mut headers_el = div().flex().flex_col().gap_0p5();
    if let Some(det) = details {
        if det.redacted_headers.is_empty() {
            headers_el = headers_el.child(
                div()
                    .type_body()
                    .text_color(palette.readable_secondary())
                    .child(tr(loc, TextKey::NoCustomHeaders)),
            );
        } else {
            for (k, v) in det.redacted_headers.iter().take(5) {
                headers_el = headers_el.child(
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .truncate()
                        .child(format!("{k}: {v}")),
                );
            }
        }
    }

    let mut retry_el = div().flex().flex_col().gap_0p5();
    if let Some(det) = details {
        if det.retry_log.is_empty() {
            retry_el = retry_el.child(
                div()
                    .type_body()
                    .text_color(palette.readable_secondary())
                    .child(tr(loc, TextKey::NoRetriesRecorded)),
            );
        } else {
            for entry in det.retry_log.iter().rev().take(4) {
                retry_el = retry_el.child(
                    div()
                        .type_body()
                        .text_color(palette.warn_text)
                        .truncate()
                        .child(format!(
                            "[seg {:02}] {}",
                            entry.segment_index.unwrap_or(0) + 1,
                            entry.message
                        )),
                );
            }
        }
    }

    let (sha_label, sha_color, sha_badge) = match &verify_state {
        Some(Sha256VerifyState::Verifying) => (
            tr(loc, TextKey::Sha256Verifying).to_string(),
            palette.cyan_text,
            None,
        ),
        Some(Sha256VerifyState::Verified(h)) => (
            format!("{} ({})", tr(loc, TextKey::Sha256Verified), truncate_chars(h, 12)),
            palette.ok_text,
            Some(AppIcon::CircleCheck),
        ),
        Some(Sha256VerifyState::Mismatch { actual, .. }) => (
            format!(
                "{} ({})",
                tr(loc, TextKey::Sha256Mismatch),
                truncate_chars(actual, 12)
            ),
            palette.danger,
            Some(AppIcon::CircleX),
        ),
        Some(Sha256VerifyState::Computed(h)) => (
            format!(
                "{}: {}",
                tr(loc, TextKey::Sha256NoExpected),
                truncate_chars(h, 16)
            ),
            palette.accent_text,
            None,
        ),
        Some(Sha256VerifyState::Error(e)) => (e.clone(), palette.danger, Some(AppIcon::CircleX)),
        None => {
            if let (Some(exp), Some(act)) = (&dl.expected_sha256, &dl.actual_sha256) {
                if exp.eq_ignore_ascii_case(act) {
                    (
                        format!(
                            "{} ({})",
                            tr(loc, TextKey::Sha256Verified),
                            truncate_chars(act, 12)
                        ),
                        palette.ok_text,
                        Some(AppIcon::CircleCheck),
                    )
                } else {
                    (
                        format!(
                            "{} ({})",
                            tr(loc, TextKey::Sha256Mismatch),
                            truncate_chars(act, 12)
                        ),
                        palette.danger,
                        Some(AppIcon::CircleX),
                    )
                }
            } else if let Some(act) = &dl.actual_sha256 {
                (
                    format!("SHA-256: {}", truncate_chars(act, 16)),
                    palette.text_muted,
                    None,
                )
            } else if let Some(exp) = &dl.expected_sha256 {
                (
                    format!("Expected: {}", truncate_chars(exp, 16)),
                    palette.text_muted,
                    None,
                )
            } else {
                ("SHA-256: —".to_string(), palette.text_muted, None)
            }
        }
    };

    let st_ver = state.clone();
    let dl_id = dl.id.clone();
    let file_path = dl.save_dir.join(&dl.filename);
    let expected_sha = dl.expected_sha256.clone();

    div()
        .w_full()
        .flex()
        .gap_6()
        .child(
            div()
                .flex_1()
                .overflow_hidden()
                .flex()
                .flex_col()
                .gap_1p5()
                // Failure cause first: the reason the download is in this state outranks URL/ETag.
                .children(
                    dl.error
                        .as_deref()
                        .filter(|error| !error.is_empty())
                        .map(|error| {
                            div()
                                .type_body()
                                .text_color(palette.danger)
                                .truncate()
                                .child(format!("{}: {}", tr(loc, TextKey::ErrorLabel), error))
                        }),
                )
                .child(
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .truncate()
                        .child(format!("URL: {}", dl.url)),
                )
                .child(
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .truncate()
                        .child(format!(
                            "{}: {} · {}: {}",
                            tr(loc, TextKey::SaveDirLabel),
                            dl.save_dir.display(),
                            tr(loc, TextKey::QueueLabel),
                            dl.queue_id
                        )),
                )
                .child(
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(format!(
                            "ETag: {} · Type: {}",
                            details.and_then(|d| d.etag.as_deref()).unwrap_or("—"),
                            details
                                .and_then(|d| d.content_type.as_deref())
                                .unwrap_or("—")
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .h(px(24.))
                                .px_2()
                                .rounded_md()
                                .bg(palette.surface_elevated)
                                .border_1()
                                .border_color(palette.border)
                                .hover(move |s| s.bg(palette.surface_hover))
                                .type_body()
                                .text_color(palette.text)
                                .flex()
                                .items_center()
                                .a11y(
                                    state,
                                    cx,
                                    loc,
                                    palette,
                                    "btn-verify-sha256",
                                    background_tab,
                                    move |_, cx| {
                                        let st_bg = st_ver.clone();
                                        let id_bg = dl_id.clone();
                                        let path_bg = file_path.clone();
                                        let exp_bg = expected_sha.clone();
                                        st_ver.update(cx, |s, cx| {
                                            s.sha256_verify.insert(
                                                id_bg.clone(),
                                                Sha256VerifyState::Verifying,
                                            );
                                            cx.notify();
                                        });
                                        let missing_msg =
                                            tr(loc, TextKey::Sha256FileMissing).to_string();
                                        cx.spawn(async move |cx| {
                                            let result = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    let mut f = std::fs::File::open(&path_bg)
                                                        .map_err(|_| missing_msg)?;
                                                    let mut hasher = Sha256::new();
                                                    let mut buf = [0u8; 65536];
                                                    loop {
                                                        let n = f
                                                            .read(&mut buf)
                                                            .map_err(|e| e.to_string())?;
                                                        if n == 0 {
                                                            break;
                                                        }
                                                        hasher.update(&buf[..n]);
                                                    }
                                                    let actual = hex::encode(hasher.finalize());
                                                    Ok::<String, String>(actual)
                                                })
                                                .await;
                                            let next_state = match result {
                                                Ok(actual) => match exp_bg {
                                                    Some(exp) if !exp.trim().is_empty() => {
                                                        if exp.trim().eq_ignore_ascii_case(&actual)
                                                        {
                                                            Sha256VerifyState::Verified(actual)
                                                        } else {
                                                            Sha256VerifyState::Mismatch {
                                                                expected: exp,
                                                                actual,
                                                            }
                                                        }
                                                    }
                                                    _ => Sha256VerifyState::Computed(actual),
                                                },
                                                Err(e) => Sha256VerifyState::Error(e),
                                            };
                                            let _ = st_bg.update(cx, |s, cx| {
                                                s.sha256_verify.insert(id_bg, next_state);
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    },
                                )
                                .child(tr(loc, TextKey::VerifySha256)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .children(sha_badge.map(|badge| app_icon(badge, 12.0, sha_color)))
                                .child(
                                    div()
                                        .font_family(FONT_MONO)
                                        .type_body()
                                        .text_color(sha_color)
                                        .truncate()
                                        .child(sha_label),
                                ),
                        ),
                ),
        )
        .child(
            div()
                .w(px(240.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .type_body()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text)
                        .child(tr(loc, TextKey::HeadersRedacted)),
                )
                .child(headers_el),
        )
        .child(
            div()
                .w(px(220.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .type_body()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text)
                        .child(tr(loc, TextKey::RetryLog)),
                )
                .child(retry_el),
        )
}

/// Sends a profile-only edit through the daemon's trusted UpdateDownload path.
pub fn send_profile_update(state: &Entity<AppState>, id: &str, profile: String, cx: &mut App) {
    // IPC handle is not available inside the inspector; the app shell consumes this queue.
    state.update(cx, |s, cx| {
        s.pending_profile_update = Some((id.to_string(), profile));
        cx.notify();
    });
}

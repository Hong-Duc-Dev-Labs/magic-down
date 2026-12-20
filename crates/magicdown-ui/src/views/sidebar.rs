use crate::a11y::{ControlExt, Surface};
use crate::i18n::{TextKey, tr};
use crate::icons::{AppIcon, ICON_SM, app_icon};
use crate::ipc_client::IpcClient;
use crate::state::{AppState, SidebarSection};
use crate::theme::{
    AppPalette, FONT_MONO, TypographyExt, category_label, category_visual, format_speed,
};
use crate::views::download_columns::SIDEBAR_WIDTH;
use gpui::*;
use gpui_component::scroll::ScrollableElement;
use gpui_component::tooltip::Tooltip;
use magicdown_protocol::{DaemonCommand, DownloadCategory, ThemeMode};
use std::sync::{Arc, LazyLock};

static BRAND_ICON: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../../../../brand/icon-48.png").to_vec(),
    ))
});

pub fn render_sidebar(
    state: &Entity<AppState>,
    ipc: &IpcClient,
    palette: AppPalette,
    background_tab: bool,
    cx: &App,
) -> impl IntoElement {
    let snap = state.read(cx);
    let loc = snap.locale();
    let current_section = snap.sidebar_section;
    let current_cat = snap.category_filter;
    let current_queue = snap.selected_queue_filter.clone();
    let speed_bps = snap.global_speed_bps;
    let peak_bps = snap.peak_speed_bps;
    let active_count = snap.active_count;
    let theme = snap.settings.theme;
    let history: std::sync::Arc<Vec<u64>> = snap.speed_history.clone();

    let primary_items = [
        (
            "all",
            tr(loc, TextKey::AllDownloads),
            SidebarSection::All,
            AppIcon::LayoutDashboard,
            snap.downloads().len(),
        ),
        (
            "unfinished",
            tr(loc, TextKey::Unfinished),
            SidebarSection::Unfinished,
            AppIcon::ArrowDown,
            snap.unfinished_count(),
        ),
        (
            "finished",
            tr(loc, TextKey::Finished),
            SidebarSection::Finished,
            AppIcon::CircleCheck,
            snap.finished_count(),
        ),
    ];

    let categories = [
        DownloadCategory::Videos,
        DownloadCategory::Music,
        DownloadCategory::Documents,
        DownloadCategory::Programs,
        DownloadCategory::Archives,
        DownloadCategory::Other,
    ];

    let mut primary_list = div().flex().flex_col().gap_0p5();
    for (id_slug, label, section, icon, count) in primary_items {
        let active = current_section == section && current_cat.is_none() && current_queue.is_none();
        let st = state.clone();
        primary_list = primary_list.child(
            div()
                .px_2p5()
                .py_1p5()
                .rounded_lg()
                .flex()
                .items_center()
                .justify_between()
                .type_body_strong()
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .bg(if active {
                    palette.surface_selected
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .text_color(if active {
                    palette.text
                } else {
                    palette.text_secondary
                })
                .hover(move |s| {
                    s.bg(if active {
                        palette.surface_selected
                    } else {
                        palette.surface_hover
                    })
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("nav-{id_slug}")),
                    label.into(),
                    Surface::Sidebar.base(),
                    background_tab,
                    move |_, cx| {
                        st.update(cx, |s, cx| {
                            // Switching sections may hide the selected row; repoint it.
                            s.select_section(section);
                            cx.notify();
                        });
                    },
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(app_icon(
                            icon,
                            15.0,
                            if active {
                                palette.accent_text
                            } else {
                                palette.text_muted
                            },
                        ))
                        .child(label),
                )
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .type_caption()
                        .text_color(if active {
                            palette.accent_text
                        } else {
                            palette.text_muted
                        })
                        .child(count.to_string()),
                ),
        );
    }

    let mut cat_list = div().flex().flex_col().gap_0p5();
    for cat in categories {
        let (icon, tint, _soft, slug) = category_visual(cat, palette);
        let label = category_label(loc, cat);
        let count = snap.category_count(cat);
        let active = current_cat == Some(cat);
        let st = state.clone();
        cat_list = cat_list.child(
            div()
                .px_2p5()
                .py_1p5()
                .rounded_lg()
                .flex()
                .items_center()
                .justify_between()
                .type_body_strong()
                .bg(if active {
                    palette.surface_selected
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .text_color(if active {
                    palette.text
                } else {
                    palette.text_secondary
                })
                .hover(move |s| {
                    s.bg(if active {
                        palette.surface_selected
                    } else {
                        palette.surface_hover
                    })
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("cat-{slug}")),
                    label.into(),
                    Surface::Sidebar.base() + 100,
                    background_tab,
                    move |_, cx| {
                        st.update(cx, |s, cx| {
                            s.toggle_category_filter(cat);
                            cx.notify();
                        });
                    },
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(app_icon(
                            icon,
                            ICON_SM,
                            if active { tint } else { palette.text_muted },
                        ))
                        .child(label),
                )
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .type_caption()
                        .text_color(palette.text_muted)
                        .child(count.to_string()),
                ),
        );
    }

    let ipc_theme = ipc.clone();
    let state_theme = state.clone();
    let state_settings = state.clone();
    let state_queues_btn = state.clone();
    let ipc_queues_btn = ipc.clone();
    let state_grabber_btn = state.clone();

    let mut queue_list = div().flex().flex_col().gap_0p5();
    for q in &snap.queues {
        let qid = q.id.clone();
        let qid_name = qid.clone();
        let active = current_queue.as_deref() == Some(qid.as_str());
        let count = snap.queue_count(&qid);
        let st_q = state.clone();
        queue_list = queue_list.child(
            div()
                .px_2p5()
                .py_1()
                .rounded_lg()
                .flex()
                .items_center()
                .justify_between()
                .type_body()
                .bg(if active {
                    palette.surface_selected
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .text_color(if active {
                    palette.text
                } else {
                    palette.text_secondary
                })
                .hover(move |s| {
                    s.bg(if active {
                        palette.surface_selected
                    } else {
                        palette.surface_hover
                    })
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("sb-q-{qid}")),
                    q.name.clone().into(),
                    Surface::Sidebar.base() + 200,
                    background_tab,
                    move |_, cx| {
                        st_q.update(cx, |s, cx| {
                            s.toggle_queue_filter(&qid);
                            cx.notify();
                        });
                    },
                )
                .child(
                    div()
                        .id(SharedString::from(format!("sb-q-name-{qid_name}")))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .tooltip({
                            let tip = q.name.clone();
                            move |window, cx| Tooltip::new(tip.clone()).build(window, cx)
                        })
                        .child(q.name.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(FONT_MONO)
                        .type_caption()
                        .text_color(palette.readable_secondary())
                        .child(count.to_string()),
                ),
        );
    }

    // Brand row and the bottom card/footer are pinned; only the nav stack between them scrolls,
    // so the theme toggle and settings stay reachable however many queues exist.
    div()
        .w(px(SIDEBAR_WIDTH))
        .h_full()
        .flex_shrink_0()
        .bg(palette.sidebar)
        .border_r_1()
        .border_color(palette.border)
        .flex()
        .flex_col()
        .child(
            // Draggable brand header aligned with the 48px titlebar
            div()
                .h(px(48.))
                .flex_shrink_0()
                .px_4()
                .window_control_area(WindowControlArea::Drag)
                .flex()
                .items_center()
                .gap_2p5()
                .child(gpui::img(BRAND_ICON.clone()).size(px(24.)))
                .child(
                    div()
                        .type_body_strong()
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette.text)
                        .child(tr(loc, TextKey::AppName)),
                ),
        )
        .child(
            div().flex_1().min_h_0().child(
                div()
                    .id("sidebar-nav-scroll")
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_2p5()
                            .pt_1()
                            .pb_2()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(primary_list)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .px_2p5()
                                            .type_caption()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text_muted)
                                            .child(tr(loc, TextKey::Categories).to_uppercase()),
                                    )
                                    .child(cat_list),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .px_2p5()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .type_caption()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(palette.text_muted)
                                                    .child(tr(loc, TextKey::Queues).to_uppercase()),
                                            )
                                            .child(
                                                div()
                                                    // 24x24 minimum target around the 12 px gear.
                                                    .w(px(24.))
                                                    .h(px(24.))
                                                    .rounded_sm()
                                                    .type_body()
                                                    .text_color(palette.accent_text)
                                                    .hover(move |s| s.bg(palette.surface_hover))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .a11y(
                                                        state,
                                                        cx,
                                                        loc,
                                                        palette,
                                                        "sb-manage-queues",
                                                        background_tab,
                                                        move |_, cx| {
                                                            ipc_queues_btn
                                                                .send(DaemonCommand::GetQueues);
                                                            ipc_queues_btn
                                                                .send(DaemonCommand::GetSchedules);
                                                            state_queues_btn.update(cx, |s, cx| {
                                                                s.open_queue_modal();
                                                                cx.notify();
                                                            });
                                                        },
                                                    )
                                                    .child(app_icon(
                                                        AppIcon::Settings,
                                                        12.0,
                                                        palette.accent_text,
                                                    )),
                                            ),
                                    )
                                    .child(queue_list)
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded_lg()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .type_body()
                                            .text_color(palette.readable_secondary())
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .a11y(
                                                state,
                                                cx,
                                                loc,
                                                palette,
                                                "sb-open-grabber",
                                                background_tab,
                                                move |_, cx| {
                                                    state_grabber_btn.update(cx, |s, cx| {
                                                        s.show_grabber_modal = true;
                                                        cx.notify();
                                                    });
                                                },
                                            )
                                            .child(app_icon(
                                                AppIcon::Globe,
                                                13.0,
                                                palette.accent_text,
                                            ))
                                            .child(tr(loc, TextKey::SiteGrabber)),
                                    ),
                            ),
                    )
                    .overflow_y_scrollbar(),
            ),
        )
        .child(
            div()
                .flex_shrink_0()
                .border_t_1()
                .border_color(palette.border_subtle)
                .p_2p5()
                .flex()
                .flex_col()
                .gap_2p5()
                .child(render_total_speed_card(
                    state,
                    cx,
                    background_tab,
                    loc,
                    history,
                    speed_bps,
                    peak_bps,
                    active_count,
                    palette,
                ))
                // Sidebar bottom footer: quick theme & settings icons. Connection state lives
                // in the status bar only (it used to be printed here as well).
                .child(
                    div()
                        .px_1p5()
                        .pt_1()
                        .border_t_1()
                        .border_color(palette.border_subtle)
                        .flex()
                        .items_center()
                        .justify_end()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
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
                                            "sidebar-theme-btn",
                                            background_tab,
                                            move |_, cx| {
                                                let mut updated = None;
                                                state_theme.update(cx, |s, cx| {
                                                    s.settings.theme =
                                                        if s.settings.theme == ThemeMode::Light {
                                                            ThemeMode::Dark
                                                        } else {
                                                            ThemeMode::Light
                                                        };
                                                    updated = Some(s.settings.clone());
                                                    cx.notify();
                                                });
                                                if let Some(next) = updated {
                                                    ipc_theme
                                                        .send(DaemonCommand::UpdateSettings(next));
                                                }
                                            },
                                        )
                                        .child(app_icon(
                                            if theme == ThemeMode::Light {
                                                AppIcon::Moon
                                            } else {
                                                AppIcon::Sun
                                            },
                                            ICON_SM,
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
                                            "sidebar-settings-btn",
                                            background_tab,
                                            move |_, cx| {
                                                state_settings.update(cx, |s, cx| {
                                                    s.show_settings = true;
                                                    cx.notify();
                                                });
                                            },
                                        )
                                        .child(app_icon(
                                            AppIcon::Settings,
                                            ICON_SM,
                                            palette.text_muted,
                                        )),
                                ),
                        ),
                ),
        )
}

/// Prism-style TOTAL SPEED card with smooth GPU-painted area-fill curve.
fn render_total_speed_card(
    state: &Entity<AppState>,
    cx: &App,
    background_tab: bool,
    loc: crate::i18n::Locale,
    history: std::sync::Arc<Vec<u64>>,
    current_bps: u64,
    peak_bps: u64,
    active_count: u32,
    palette: AppPalette,
) -> impl IntoElement {
    div()
        .a11y(
            state,
            cx,
            loc,
            palette,
            "speed-card",
            background_tab,
            move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(format!(
                    "{} {} · {} {}",
                    tr(loc, TextKey::SpeedGraph),
                    format_speed(current_bps),
                    tr(loc, TextKey::Peak),
                    format_speed(peak_bps)
                )))
            },
        )
        .p_3()
        .rounded_xl()
        .bg(palette.surface)
        .border_1()
        .border_color(palette.border)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .type_caption()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_muted)
                        .child(tr(loc, TextKey::SpeedGraph).to_uppercase()),
                )
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_md()
                        .bg(palette.accent_soft)
                        .type_body()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_text)
                        .child(format!("{active_count} {}", tr(loc, TextKey::ActiveSuffix))),
                ),
        )
        .child(
            div()
                .font_family(FONT_MONO)
                .type_title()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text)
                .child(format_speed(current_bps)),
        )
        .child(render_speed_area_chart(history, palette, px(44.)))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .font_family(FONT_MONO)
                .type_caption()
                .text_color(palette.text_muted)
                .child(format!(
                    "{} {}",
                    tr(loc, TextKey::Peak),
                    format_speed(peak_bps)
                )),
        )
}

/// Reusable smooth GPU area-fill chart using `PathBuilder` (shared by Sidebar & Inspector Speed tab).
pub fn render_speed_area_chart(
    history: std::sync::Arc<Vec<u64>>,
    palette: AppPalette,
    height: Pixels,
) -> impl IntoElement {
    let stroke_color = palette.accent_hover;
    let fill_color = palette.accent_soft;
    let baseline_color = palette.border;

    canvas(
        move |_bounds, _window, _cx| history.clone(),
        move |bounds, data: std::sync::Arc<Vec<u64>>, window, _cx| {
            let data = data.as_slice();
            let w: f32 = bounds.size.width.into();
            let h: f32 = bounds.size.height.into();
            if w <= 2.0 || h <= 2.0 {
                return;
            }

            // Subtle baseline
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x, bounds.origin.y + px(h - 1.0)),
                    size(px(w), px(1.0)),
                ),
                baseline_color,
            ));

            let n = data.len();
            if n < 2 {
                return;
            }
            let max_val = data.iter().copied().max().unwrap_or(0);
            if max_val == 0 {
                return;
            }
            let max_f = max_val as f32;
            let step_x = w / (n - 1) as f32;

            let mut pts = Vec::with_capacity(n);
            for (i, &v) in data.iter().enumerate() {
                let x = bounds.origin.x + px(i as f32 * step_x);
                let ratio = (v as f32 / max_f).clamp(0.0, 1.0);
                let y = bounds.origin.y + px(h - 2.0 - ratio * (h - 6.0));
                pts.push(point(x, y));
            }

            // Area fill polygon
            let mut area = PathBuilder::fill();
            area.move_to(point(bounds.origin.x, bounds.origin.y + px(h)));
            for &p in &pts {
                area.line_to(p);
            }
            area.line_to(point(bounds.origin.x + px(w), bounds.origin.y + px(h)));
            area.close();
            if let Ok(path) = area.build() {
                window.paint_path(path, fill_color);
            }

            // Crisp top stroke
            let mut line = PathBuilder::stroke(px(1.75));
            line.move_to(pts[0]);
            for &p in &pts[1..] {
                line.line_to(p);
            }
            if let Ok(path) = line.build() {
                window.paint_path(path, stroke_color);
            }
        },
    )
    .w_full()
    .h(height)
}

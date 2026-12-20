use crate::a11y::{ControlExt, Surface};
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, ICON_SM, app_icon};
use crate::ipc_client::IpcClient;
use crate::state::AppState;
use crate::theme::{AppPalette, FONT_MONO, TypographyExt};
use crate::views::settings::{prism_stepper, prism_toggle};
use gpui::*;
use gpui_component::input::{Input, InputState};
use magicdown_protocol::{BatchAddRequest, DaemonCommand, SiteGrabRequest};

/// `{}`-placeholder format with ordered substitution: each `replacen(..., 1)` fills only the
/// next placeholder, unlike `str::replace` which would overwrite every occurrence.
pub fn grab_source_depth_text(loc: Locale, source_tag: &str, depth: u8) -> String {
    tr(loc, TextKey::GrabSourceDepthFormat)
        .replacen("{}", source_tag, 1)
        .replacen("{}", &depth.to_string(), 1)
}

pub fn grab_pages_items_text(loc: Locale, pages: u16, items: usize, truncated: bool) -> String {
    tr(loc, TextKey::GrabPagesItemsFormat)
        .replacen("{}", &pages.to_string(), 1)
        .replacen("{}", &items.to_string(), 1)
        .replacen(
            "{}",
            if truncated {
                tr(loc, TextKey::GrabTruncatedSuffix)
            } else {
                ""
            },
            1,
        )
}

pub fn render_grabber_modal(
    state: &Entity<AppState>,
    url_input: Option<&Entity<InputState>>,
    ext_input: Option<&Entity<InputState>>,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> Option<impl IntoElement> {
    let st = state.read(cx);
    if !st.show_grabber_modal {
        return None;
    }
    let url_input = url_input?;
    let ext_input = ext_input?;

    let loc = st.locale();
    let scanning = st.grabber_scanning;
    let max_depth = st.grabber_max_depth;
    let max_pages = st.grabber_max_pages;
    let same_domain = st.grabber_same_domain;
    let result = st.grabber_result.clone();
    let selected_urls = st.grabber_selected_urls.clone();
    let err = st.grabber_error.clone();

    let st_bg = state.clone();
    let st_x = state.clone();
    let st_close = state.clone();
    let st_dm = state.clone();
    let st_dp = state.clone();
    let st_pm = state.clone();
    let st_pp = state.clone();
    let st_dom = state.clone();
    let st_scan = state.clone();
    let ipc_scan = ipc.clone();
    let url_for_scan = url_input.clone();
    let ext_for_scan = ext_input.clone();

    let mut items_list = div().flex().flex_col().gap_1();
    if let Some(res) = &result {
        for (idx, item) in res.items.iter().enumerate() {
            let item_url = item.url.clone();
            let checked = selected_urls.contains(&item_url);
            let st_chk = state.clone();
            items_list = items_list.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .bg(if checked {
                        palette.surface_selected
                    } else {
                        palette.bg
                    })
                    .border_1()
                    .border_color(if checked {
                        palette.accent
                    } else {
                        palette.border_subtle
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .a11y_dyn(
                        state,
                        cx,
                        palette,
                        SharedString::from(format!("grab-item-{idx}")),
                        item.filename.clone().into(),
                        Surface::GrabberDialog.base() + idx as isize,
                        true,
                        move |_, cx| {
                            st_chk.update(cx, |s, cx| {
                                if s.grabber_selected_urls.contains(&item_url) {
                                    s.grabber_selected_urls.remove(&item_url);
                                } else {
                                    s.grabber_selected_urls.insert(item_url.clone());
                                }
                                cx.notify();
                            });
                        },
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .flex_1()
                            .child(app_icon(
                                if checked {
                                    AppIcon::CircleCheck
                                } else {
                                    AppIcon::CircleX
                                },
                                13.0,
                                if checked {
                                    palette.accent_text
                                } else {
                                    palette.text_muted
                                },
                            ))
                            .child(
                                div()
                                    .type_body()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text)
                                    .truncate()
                                    .child(item.filename.clone()),
                            ),
                    )
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .type_body()
                            .text_color(palette.readable_secondary())
                            .child(grab_source_depth_text(loc, &item.source_tag, item.depth)),
                    ),
            );
        }
    }

    let st_sel_all = state.clone();
    let st_desel = state.clone();
    let st_dl = state.clone();
    let ipc_dl = ipc.clone();
    let selected_count = selected_urls.len();

    Some(
        div()
            .id("grabber-modal-backdrop")
            .absolute()
            .inset_0()
            .p_6()
            .bg(palette.scrim())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                st_bg.update(cx, |s, cx| {
                    s.show_grabber_modal = false;
                    cx.notify();
                });
            })
            .child(
                div()
                    .id("grabber-modal-card")
                    .w(px(680.))
                    .max_w_full()
                    .max_h(relative(1.))
                    .min_h_0()
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px_5()
                            .py_4()
                            .rounded_t_xl()
                            .border_b_1()
                            .border_color(palette.border_subtle)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .type_body_strong()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text)
                                            .child(tr(loc, TextKey::SiteGrabberTitle)),
                                    )
                                    .child(
                                        div()
                                            .type_body()
                                            .text_color(palette.readable_secondary())
                                            .child(tr(loc, TextKey::SiteGrabberSubtitle)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded_lg()
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .a11y(state, cx, loc, palette, "close-grabber-x", true, move |_, cx| {
                                        st_x.update(cx, |s, cx| {
                                            s.show_grabber_modal = false;
                                            cx.notify();
                                        });
                                    })
                                    .child(app_icon(AppIcon::Close, ICON_SM, palette.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .id("grabber-modal-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_5()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .child(tr(loc, TextKey::RootUrl)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        crate::a11y::input_frame(
                                            cx,
                                            palette,
                                            url_input,
                                            div()
                                                .flex_1()
                                                .h(px(34.))
                                                .px_3()
                                                .rounded_lg()
                                                .bg(palette.bg)
                                                .border_1()
                                                .border_color(palette.border)
                                                .flex()
                                                .items_center(),
                                        )
                                        .child(Input::new(url_input).appearance(false)),
                                    )
                                    .child(
                                        div()
                                            .h(px(34.))
                                            .px_3p5()
                                            .rounded_lg()
                                            .bg(palette.accent)
                                            .hover(move |s| s.bg(palette.accent_hover))
                                            .flex()
                                            .items_center()
                                            .type_body()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.on_accent)
                                            .a11y(state, cx, loc, palette, "btn-scan-site", true, move |_, cx| {
                                                let url = url_for_scan.read(cx).value().trim().to_string();
                                                if url.is_empty() {
                                                    return;
                                                }
                                                let ext_raw = ext_for_scan.read(cx).value().to_string();
                                                let extensions: Vec<String> = ext_raw
                                                    .split(',')
                                                    .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                                                    .filter(|s| !s.is_empty())
                                                    .collect();
                                                let (max_depth, max_pages, same_domain_only) = {
                                                    let s = st_scan.read(cx);
                                                    (s.grabber_max_depth, s.grabber_max_pages, s.grabber_same_domain)
                                                };
                                                st_scan.update(cx, |s, cx| {
                                                    s.grabber_scanning = true;
                                                    s.grabber_error = None;
                                                    cx.notify();
                                                });
                                                ipc_scan.send(DaemonCommand::ScanSite(SiteGrabRequest {
                                                    url,
                                                    max_depth,
                                                    max_pages,
                                                    same_domain_only,
                                                    extensions,
                                                }));
                                            })
                                            .child(if scanning {
                                                tr(loc, TextKey::Scanning)
                                            } else {
                                                tr(loc, TextKey::ScanSite)
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .px_3()
                                    .py_2()
                                    .rounded_xl()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(div().type_body().text_color(palette.readable_secondary()).child(tr(loc, TextKey::MaxDepth)))
                                            .child(prism_stepper(
                                                state,
                                                cx,
                                                loc,
                                                Surface::GrabberDialog,
                                                "grab-depth",
                                                tr(loc, TextKey::MaxDepth),
                                                max_depth,
                                                palette,
                                                move |_, cx| {
                                                    st_dm.update(cx, |s, cx| {
                                                        s.grabber_max_depth = s.grabber_max_depth.saturating_sub(1).max(1);
                                                        cx.notify();
                                                    });
                                                },
                                                move |_, cx| {
                                                    st_dp.update(cx, |s, cx| {
                                                        s.grabber_max_depth = (s.grabber_max_depth + 1).min(3);
                                                        cx.notify();
                                                    });
                                                },
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(div().type_body().text_color(palette.readable_secondary()).child(tr(loc, TextKey::MaxPages)))
                                            .child(prism_stepper(
                                                state,
                                                cx,
                                                loc,
                                                Surface::GrabberDialog,
                                                "grab-pages",
                                                tr(loc, TextKey::MaxPages),
                                                max_pages.clamp(10, 100) as u8,
                                                palette,
                                                move |_, cx| {
                                                    st_pm.update(cx, |s, cx| {
                                                        s.grabber_max_pages = s.grabber_max_pages.saturating_sub(10).max(10);
                                                        cx.notify();
                                                    });
                                                },
                                                move |_, cx| {
                                                    st_pp.update(cx, |s, cx| {
                                                        s.grabber_max_pages = (s.grabber_max_pages + 10).min(100);
                                                        cx.notify();
                                                    });
                                                },
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(div().type_body().text_color(palette.readable_secondary()).child(tr(loc, TextKey::SameDomainOnly)))
                                            .child(prism_toggle(
                                                state,
                                                cx,
                                                "grab-same-domain",
                                                same_domain,
                                                palette,
                                                move |_, cx| {
                                                    st_dom.update(cx, |s, cx| {
                                                        s.grabber_same_domain = !s.grabber_same_domain;
                                                        cx.notify();
                                                    });
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .child(tr(loc, TextKey::ExtensionsLabel)),
                            )
                            .child(
                                crate::a11y::input_frame(
                                    cx,
                                    palette,
                                    ext_input,
                                    div()
                                        .h(px(32.))
                                        .px_3()
                                        .rounded_lg()
                                        .bg(palette.bg)
                                        .border_1()
                                        .border_color(palette.border)
                                        .flex()
                                        .items_center(),
                                )
                                .child(Input::new(ext_input).appearance(false)),
                            )
                            .children(err.map(|msg| {
                                div()
                                    .px_3()
                                    .py_2()
                                    .rounded_lg()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.danger)
                                    .type_body()
                                    .text_color(palette.danger)
                                    .child(msg)
                            }))
                            .children(result.as_ref().map(|res| {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .type_body()
                                            .text_color(palette.readable_secondary())
                                            .child(grab_pages_items_text(
                                                loc,
                                                res.pages_scanned,
                                                res.items.len(),
                                                res.truncated,
                                            ))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .min_h(px(24.))
                                                            .flex()
                                                            .items_center()
                                                            .text_color(palette.accent_text)
                                                            .a11y(state, cx, loc, palette, "grab-select-all", true, move |_, cx| {
                                                                st_sel_all.update(cx, |s, cx| {
                                                                    if let Some(r) = &s.grabber_result {
                                                                        s.grabber_selected_urls = r.items.iter().map(|i| i.url.clone()).collect();
                                                                    }
                                                                    cx.notify();
                                                                });
                                                            })
                                                            .child(tr(loc, TextKey::SelectAll)),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_h(px(24.))
                                                            .flex()
                                                            .items_center()
                                                            .text_color(palette.readable_secondary())
                                                            .a11y(state, cx, loc, palette, "grab-deselect-all", true, move |_, cx| {
                                                                st_desel.update(cx, |s, cx| {
                                                                    s.grabber_selected_urls.clear();
                                                                    cx.notify();
                                                                });
                                                            })
                                                            .child(tr(loc, TextKey::DeselectAll)),
                                                    ),
                                            ),
                                    )
                                    .child(items_list)
                            })),
                    )
                    .child(
                        div()
                            .px_5()
                            .py_3()
                            .rounded_b_xl()
                            .border_t_1()
                            .border_color(palette.border_subtle)
                            .bg(palette.sidebar)
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .px_3p5()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(palette.surface_elevated)
                                    .border_1()
                                    .border_color(palette.border)
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .a11y(state, cx, loc, palette, "btn-close-grabber", true, move |_, cx| {
                                        st_close.update(cx, |s, cx| {
                                            s.show_grabber_modal = false;
                                            cx.notify();
                                        });
                                    })
                                    .child(tr(loc, TextKey::Close)),
                            )
                            .child({
                                // Nothing eligible selected: the bulk action is inert and must
                                // not look armed.
                                let button = div()
                                    .px_4()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(if selected_count > 0 {
                                        palette.accent
                                    } else {
                                        palette.disabled_bg()
                                    })
                                    .border_1()
                                    .border_color(palette.border)
                                    .type_body()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if selected_count > 0 {
                                        palette.on_accent
                                    } else {
                                        palette.disabled_fg()
                                    })
                                    .child(format!(
                                        "{} ({selected_count})",
                                        tr(loc, TextKey::DownloadSelected)
                                    ));
                                if selected_count == 0 {
                                    button.id("btn-download-grabbed")
                                } else {
                                    button
                                        .hover(move |s| s.bg(palette.accent_hover))
                                        .a11y(state, cx, loc, palette, "btn-download-grabbed", true, move |_, cx| {
                                            if st_dl.read(cx).add_batch_submitting {
                                                return;
                                            }
                                            let urls: Vec<String> = st_dl
                                                .read(cx)
                                                .grabber_selected_urls
                                                .iter()
                                                .cloned()
                                                .collect();
                                            if urls.is_empty() {
                                                return;
                                            }
                                            let conns =
                                                st_dl.read(cx).settings.default_connections;
                                            st_dl.update(cx, |s, cx| {
                                                s.add_batch_submitting = true;
                                                cx.notify();
                                            });
                                            ipc_dl.send(DaemonCommand::AddBatchDownloads(
                                                BatchAddRequest {
                                                    urls,
                                                    save_dir: None,
                                                    category: None,
                                                    connections: Some(conns),
                                                    start_immediately: true,
                                                    queue_id: None,
                                                },
                                            ));
                                        })
                                }
                            }),
                    ),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::{grab_pages_items_text, grab_source_depth_text};
    use crate::i18n::Locale;

    #[test]
    fn grabber_formats_keep_every_placeholder_value_distinct() {
        assert_eq!(
            grab_source_depth_text(Locale::En, "html", 2),
            "html · d2"
        );
        assert_eq!(
            grab_source_depth_text(Locale::Vi, "html", 2),
            "html · cấp 2"
        );
        assert_eq!(
            grab_pages_items_text(Locale::En, 5, 12, false),
            "5 pages · 12 items"
        );
        assert_eq!(
            grab_pages_items_text(Locale::En, 5, 12, true),
            "5 pages · 12 items (truncated)"
        );
        assert_eq!(
            grab_pages_items_text(Locale::Vi, 5, 12, true),
            "5 trang · 12 mục (đã cắt bớt)"
        );
    }
}

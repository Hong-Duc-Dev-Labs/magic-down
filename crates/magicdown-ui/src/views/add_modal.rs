use crate::a11y::{ControlExt, Surface};
use crate::i18n::{TextKey, tr};
use crate::icons::{AppIcon, ICON_SM, app_icon};
use crate::ipc_client::IpcClient;
use crate::platform;
use crate::state::{AddModalTab, AppState, RequestKind};
use crate::theme::{AppPalette, FONT_MONO, TypographyExt, format_bytes};
use crate::views::form_fields;
use crate::views::settings::{prism_stepper, prism_toggle};
use gpui::*;
use gpui_component::input::{Input, InputState};
use magicdown_protocol::{
    AddDownloadRequest, BatchAddRequest, DaemonCommand, DownloadListFormat,
    SUPPORTED_CLIENT_PROFILES,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Prism-styled, zero-click-safe Add Download dialog with Single URL, Batch Pattern,
/// Import/Export, SHA-256 verification, Queue assignment, and Media options.
#[allow(clippy::too_many_arguments)]
pub fn render_add_modal(
    state: &Entity<AppState>,
    url_input: Option<&Entity<InputState>>,
    dir_input: Option<&Entity<InputState>>,
    filename_input: Option<&Entity<InputState>>,
    note_input: Option<&Entity<InputState>>,
    sha_input: Option<&Entity<InputState>>,
    batch_input: Option<&Entity<InputState>>,
    import_input: Option<&Entity<InputState>>,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> Option<impl IntoElement> {
    let st = state.read(cx);
    if !st.show_add_modal {
        return None;
    }
    let url_input = url_input?;
    let dir_input = dir_input?;
    let filename_input = filename_input?;
    let note_input = note_input?;
    let sha_input = sha_input?;
    let batch_input = batch_input?;
    let import_input = import_input?;

    let loc = st.locale();
    let active_tab = st.add_modal_tab;
    let connections = st.add_connections;
    let selected_profile = st.add_client_profile.clone();
    let start_now = st.add_start_immediately;
    let probing = st.add_probing;
    let probe_res = st.add_probe_result.clone();
    let media_res = st.add_media_result.clone();
    let selected_fmt = st.add_selected_format_id.clone();
    let selected_queue = st.add_queue_id.clone();
    let queues = st.queues.clone();
    let m_subs = st.add_media_subtitles;
    let m_chap = st.add_media_chapters;
    let m_spon = st.add_media_sponsorblock;
    let m_accel = st.add_media_accelerate_http;
    let batch_expanded = st.batch_expanded_urls.clone();
    let import_fmt = st.batch_import_format;
    let export_text = st.batch_export_text.clone();
    let err = st.add_error.clone();
    let selected_category = st.add_category;
    let category_menu_open = st.add_category_menu_open;
    let note_open = st.add_note_open;
    // Live URL text: drives the inline message and the disabled footer button.
    let url_value = url_input.read(cx).value().to_string();
    let add_submitting = st.add_submitting;
    let can_submit =
        !probing && !add_submitting && form_fields::is_valid_download_url(&url_value);

    let st_close_x = state.clone();

    let st_backdrop = state.clone();

    let st_close_btn = state.clone();

    let st_probe = state.clone();
    let url_for_probe = url_input.clone();
    let ipc_probe = ipc.clone();

    let st_media = state.clone();
    let url_for_media = url_input.clone();
    let ipc_media = ipc.clone();

    let st_minus = state.clone();
    let st_plus = state.clone();
    let st_start_toggle = state.clone();

    let st_submit = state.clone();
    let url_for_submit = url_input.clone();
    let dir_for_submit = dir_input.clone();
    let filename_for_submit = filename_input.clone();
    let note_for_submit = note_input.clone();
    let sha_for_submit = sha_input.clone();
    let ipc_submit = ipc.clone();

    let mut media_picker = div().flex().flex_wrap().gap_1p5();
    if let Some(m) = &media_res {
        for (fmt_index, fmt) in m.formats.iter().take(6).enumerate() {
            let fid = fmt.format_id.clone();
            let active = selected_fmt.as_deref() == Some(fid.as_str());
            let st_fmt = state.clone();
            let label = format!(
                "{} {}",
                fmt.resolution.as_deref().unwrap_or(&fmt.ext),
                fmt.note.as_deref().unwrap_or("")
            );
            media_picker = media_picker.child(
                div()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .type_caption()
                    .bg(if active {
                        palette.accent_soft
                    } else {
                        palette.surface
                    })
                    .border_1()
                    .border_color(if active {
                        palette.accent
                    } else {
                        palette.border
                    })
                    .text_color(if active {
                        palette.accent_text
                    } else {
                        palette.text_secondary
                    })
                    .a11y_dyn(
                        state,
                        cx,
                        palette,
                        SharedString::from(format!("fmt-{fid}")),
                        label.clone().into(),
                        Surface::AddDialog.base() + 300 + fmt_index as isize,
                        true,
                        move |_, cx| {
                            st_fmt.update(cx, |s, cx| {
                                s.add_selected_format_id = Some(fid.clone());
                                cx.notify();
                            });
                        },
                    )
                    .child(label),
            );
        }
    }

    let mut queue_pills = div().flex().flex_wrap().gap_1();
    for (queue_index, q) in queues.iter().enumerate() {
        let qid = q.id.clone();
        let active = selected_queue.as_deref().unwrap_or("main") == qid.as_str();
        let st_q = state.clone();
        queue_pills = queue_pills.child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .type_caption()
                .bg(if active {
                    palette.accent_soft
                } else {
                    palette.surface
                })
                .border_1()
                .border_color(if active {
                    palette.accent
                } else {
                    palette.border
                })
                .text_color(if active {
                    palette.accent_text
                } else {
                    palette.readable_secondary()
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("add-q-{qid}")),
                    q.name.clone().into(),
                    Surface::AddDialog.base() + 400 + queue_index as isize,
                    true,
                    move |_, cx| {
                        st_q.update(cx, |s, cx| {
                            s.add_queue_id = Some(qid.clone());
                            cx.notify();
                        });
                    },
                )
                .child(q.name.clone()),
        );
    }

    let mut profile_pills = div().flex().flex_wrap().gap_1();
    for (profile_index, id) in std::iter::once("default")
        .chain(SUPPORTED_CLIENT_PROFILES.iter().copied())
        .enumerate()
    {
        let active = match (id, selected_profile.as_deref()) {
            ("default", None) => true,
            ("default", Some(_)) => false,
            (id, Some(sel)) => id == sel,
            (_, None) => false,
        };
        let st_p = state.clone();
        let value = (id != "default").then(|| id.to_string());
        profile_pills = profile_pills.child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .type_caption()
                .bg(if active {
                    palette.accent_soft
                } else {
                    palette.surface
                })
                .border_1()
                .border_color(if active {
                    palette.accent
                } else {
                    palette.border
                })
                .text_color(if active {
                    palette.accent_text
                } else {
                    palette.readable_secondary()
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("add-profile-{id}")),
                    tr(loc, TextKey::FingerprintPrefix)
                        .replace("{}", id)
                        .into(),
                    Surface::AddDialog.base() + 500 + profile_index as isize,
                    true,
                    move |_, cx| {
                        st_p.update(cx, |s, cx| {
                            s.add_client_profile = value.clone();
                            cx.notify();
                        });
                    },
                )
                .child(id.to_string()),
        );
    }

    let tab_single_st = state.clone();
    let tab_batch_st = state.clone();

    let batch_for_expand = batch_input.clone();
    let ipc_expand = ipc.clone();
    let st_queue_batch = state.clone();
    let ipc_queue_batch = ipc.clone();
    let import_for_send = import_input.clone();
    let st_import = state.clone();
    let ipc_import = ipc.clone();
    let ipc_exp_json = ipc.clone();
    let ipc_exp_txt = ipc.clone();

    let probe_btn = div()
        .h(px(34.))
        .px_3()
        .rounded_lg()
        .bg(palette.surface_elevated)
        .border_1()
        .border_color(palette.border)
        .hover(move |s| s.bg(palette.surface_hover))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1p5()
        .type_caption()
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text)
        .a11y(
            state,
            cx,
            loc,
            palette,
            "btn-probe-url",
            true,
            move |_, cx| {
                let url = url_for_probe.read(cx).value().to_string();
                if !form_fields::is_valid_download_url(&url) {
                    st_probe.update(cx, |s, cx| {
                        let loc = s.locale();
                        s.add_error = Some(tr(loc, TextKey::InvalidUrlInline).to_string());
                        cx.notify();
                    });
                    return;
                }
                let seq = st_probe.update(cx, |s, cx| {
                let seq = s.begin_probe(&url);
                cx.notify();
                seq
            });
            ipc_probe.send_correlated(
                RequestKind::ProbeUrl,
                seq,
                DaemonCommand::ProbeUrl {
                    url,
                    headers: BTreeMap::new(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                },
            );
        })
        .child(app_icon(AppIcon::Search, 12.0, palette.accent_text))
        .child(if probing {
            tr(loc, TextKey::Probing)
        } else {
            tr(loc, TextKey::Probe)
        });

    let media_btn = div()
        .h(px(34.))
        .px_3()
        .rounded_lg()
        .bg(palette.surface_elevated)
        .border_1()
        .border_color(palette.border)
        .hover(move |s| s.bg(palette.surface_hover))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1p5()
        .type_caption()
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text)
        .a11y(
            state,
            cx,
            loc,
            palette,
            "btn-probe-media",
            true,
            move |_, cx| {
                let url = url_for_media.read(cx).value().to_string();
                if !form_fields::is_valid_download_url(&url) {
                    st_media.update(cx, |s, cx| {
                        let loc = s.locale();
                        s.add_error = Some(tr(loc, TextKey::InvalidUrlInline).to_string());
                        cx.notify();
                    });
                    return;
                }
                let seq = st_media.update(cx, |s, cx| {
                let seq = s.begin_probe(&url);
                cx.notify();
                seq
            });
            ipc_media.send_correlated(
                RequestKind::ProbeMedia,
                seq,
                DaemonCommand::ProbeMedia {
                    url,
                    headers: Default::default(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                },
            );
        })
        .child(app_icon(AppIcon::Frame, 12.0, palette.text_muted))
        .child(tr(loc, TextKey::Media));

    let url_trailing = div()
        .flex()
        .items_center()
        .gap_2()
        .child(probe_btn)
        .child(media_btn)
        .into_any_element();

    let pick_dir = {
        let st_pick = state.clone();
        let dir_entity = dir_input.clone();
        move |window: &mut Window, cx: &mut App| {
            let start = dir_entity.read(cx).value().to_string();
            let loc = st_pick.read(cx).locale();
            let prompt = platform::pick_folder(
                (!start.trim().is_empty()).then_some(start),
                tr(loc, TextKey::ChooseFolderTitle).to_string(),
                Some(window),
            );
            let st_pick = st_pick.clone();
            let dir_entity = dir_entity.clone();
            window
                .spawn(cx, async move |cx| {
                    let Some(path) = prompt.await.ok().flatten() else {
                        return;
                    };
                    let value = path.to_string_lossy().to_string();
                    let _ = cx.update(|window, cx| {
                        st_pick.update(cx, |s, cx| {
                            s.add_save_dir = value.clone();
                            s.add_save_dir_dirty = true;
                            cx.notify();
                        });
                        dir_entity.update(cx, |input, cx| input.set_value(value, window, cx));
                    });
                })
                .detach();
        }
    };

    let on_category_toggle = {
        let st_c = state.clone();
        move |_: &mut Window, cx: &mut App| {
            st_c.update(cx, |s, cx| {
                s.add_category_menu_open = !s.add_category_menu_open;
                cx.notify();
            });
        }
    };
    let on_category_select = {
        let st_c = state.clone();
        let dir_for_category = dir_input.clone();
        move |category, window: &mut Window, cx: &mut App| {
            let next_dir = st_c.update(cx, |s, cx| {
                let next = s.select_add_category(category);
                cx.notify();
                next
            });
            if let Some(next) = next_dir {
                dir_for_category.update(cx, |input, cx| input.set_value(next, window, cx));
            }
        }
    };
    let on_note_toggle = {
        let st_n = state.clone();
        move |_: &mut Window, cx: &mut App| {
            st_n.update(cx, |s, cx| {
                s.add_note_open = !s.add_note_open;
                cx.notify();
            });
        }
    };

    let note_section = div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .a11y(
                    state,
                    cx,
                    loc,
                    palette,
                    "add-note-toggle",
                    true,
                    on_note_toggle,
                )
                .child(app_icon(
                    if note_open {
                        AppIcon::ChevronDown
                    } else {
                        AppIcon::ChevronRight
                    },
                    12.0,
                    palette.text_muted,
                ))
                .child(
                    div()
                        .type_caption()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.readable_secondary())
                        .child(tr(loc, TextKey::AddNoteLabel)),
                ),
        )
        // The section header already says "Note"; the shared box completes the field.
        .children(note_open.then(|| form_fields::note_input_box(cx, palette, note_input)));

    let single_body = div()
        .flex()
        .flex_col()
        .gap_3()
        // Validation lives directly under the URL it belongs to, inside the scroll region.
        .child(form_fields::url_field(
            cx,
            loc,
            palette,
            TextKey::DownloadUrl,
            url_input,
            &url_value,
            false,
            false,
            Some(url_trailing),
        ))
        .children(
            err.clone()
                .map(|msg| form_error_row(state, cx, msg, loc, palette)),
        )
        .child(form_fields::filename_field(
            cx,
            loc,
            palette,
            filename_input,
        ))
        .child(form_fields::folder_field(
            state,
            cx,
            loc,
            palette,
            form_fields::FormSurface::Add,
            dir_input,
            pick_dir,
        ))
        .child(form_fields::category_field(
            state,
            cx,
            loc,
            palette,
            form_fields::FormSurface::Add,
            selected_category,
            category_menu_open,
            on_category_toggle,
            on_category_select,
        ))
        .child(note_section)
        .when_some(probe_res, |this, pr| {
            this.child(
                div()
                    .p_3()
                    .rounded_xl()
                    .bg(palette.bg)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .type_caption()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text)
                            .truncate()
                            .child(pr.filename),
                    )
                    .child(div().text_color(palette.readable_secondary()).child(format!(
                            "{} · {}",
                            pr.total_bytes
                                .map(format_bytes)
                                .unwrap_or_else(|| tr(loc, TextKey::UnknownSize).into()),
                            if pr.supports_range {
                                tr(loc, TextKey::MultiSegment)
                            } else {
                                tr(loc, TextKey::SingleStream)
                            },
                        ))),
            )
        })
        .when_some(media_res.as_ref(), |this, m| {
            let st_sub = state.clone();
            let st_ch = state.clone();
            let st_sp = state.clone();
            let st_ac = state.clone();
            this.child(
                div()
                    .p_3()
                    .rounded_xl()
                    .bg(palette.bg)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .type_caption()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text)
                            .child(
                                tr(loc, TextKey::MediaPrefix)
                                    .replace("{}", &m.title),
                            ),
                    )
                    .child(media_picker)
                    .child(
                        div()
                            .pt_1()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_3()
                            .child(media_opt_chip(
                                state,
                                cx,
                                palette,
                                600,
                                "m-sub",
                                tr(loc, TextKey::Subtitles),
                                m_subs,
                                move |_, cx| {
                                    st_sub.update(cx, |s, cx| {
                                        s.add_media_subtitles = !s.add_media_subtitles;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(media_opt_chip(
                                state,
                                cx,
                                palette,
                                610,
                                "m-chap",
                                tr(loc, TextKey::Chapters),
                                m_chap,
                                move |_, cx| {
                                    st_ch.update(cx, |s, cx| {
                                        s.add_media_chapters = !s.add_media_chapters;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(media_opt_chip(
                                state,
                                cx,
                                palette,
                                620,
                                "m-spon",
                                tr(loc, TextKey::SponsorBlock),
                                m_spon,
                                move |_, cx| {
                                    st_sp.update(cx, |s, cx| {
                                        s.add_media_sponsorblock = !s.add_media_sponsorblock;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(media_opt_chip(
                                state,
                                cx,
                                palette,
                                630,
                                "m-accel",
                                tr(loc, TextKey::AccelerateHttp),
                                m_accel,
                                move |_, cx| {
                                    st_ac.update(cx, |s, cx| {
                                        s.add_media_accelerate_http = !s.add_media_accelerate_http;
                                        cx.notify();
                                    });
                                },
                            )),
                    ),
            )
        })
        // Optional SHA-256 + Queue selector (wraps on narrow widths so queue pills never clip)
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.))
                        .h(px(32.))
                        .px_3()
                        .rounded_lg()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .items_center()
                        .track_focus(&crate::a11y::frame_handle(cx, sha_input))
                        .focus(move |style| crate::a11y::focus_ring_style(style, palette))
                        .child(Input::new(sha_input).appearance(false)),
                )
                .child(queue_pills),
        )
        // Options Card
        .child(
            div()
                .px_4()
                .py_2p5()
                .rounded_xl()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border_subtle)
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(
                            div()
                                .type_caption()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.readable_secondary())
                                .child(tr(loc, TextKey::Connections)),
                        )
                        .child(prism_stepper(
                            state,
                            cx,
                            loc,
                            Surface::AddDialog,
                            "add-conn",
                            tr(loc, TextKey::Connections),
                            connections,
                            palette,
                            move |_, cx| {
                                st_minus.update(cx, |s, cx| {
                                    s.add_connections = s.add_connections.saturating_sub(1).max(1);
                                    cx.notify();
                                });
                            },
                            move |_, cx| {
                                st_plus.update(cx, |s, cx| {
                                    s.add_connections = (s.add_connections + 1).min(32);
                                    cx.notify();
                                });
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(
                            div()
                                .type_caption()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.readable_secondary())
                                .child(tr(loc, TextKey::StartImmediately)),
                        )
                        .child(prism_toggle(
                            state,
                            cx,
                            "toggle-start-now",
                            start_now,
                            palette,
                            move |_, cx| {
                                st_start_toggle.update(cx, |s, cx| {
                                    s.add_start_immediately = !s.add_start_immediately;
                                    cx.notify();
                                });
                            },
                        )),
                ),
        )
        // Advanced: browser fingerprint profile
        .child(
            div()
                .px_4()
                .py_2p5()
                .rounded_xl()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border_subtle)
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .type_caption()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.readable_secondary())
                        .child(tr(loc, TextKey::FingerprintProfileLabel)),
                )
                .child(profile_pills),
        );

    let formats = [
        (DownloadListFormat::Txt, "TXT"),
        (DownloadListFormat::Json, "JSON"),
        (DownloadListFormat::Ef2, "EF2"),
    ];
    let mut fmt_pills = div().flex().items_center().gap_1();
    for (fmt_index, (fmt, lbl)) in formats.into_iter().enumerate() {
        let active = import_fmt == fmt;
        let st_f = state.clone();
        fmt_pills = fmt_pills.child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .type_caption()
                .bg(if active {
                    palette.accent
                } else {
                    palette.surface
                })
                .border_1()
                .border_color(if active {
                    palette.accent_hover
                } else {
                    palette.border
                })
                .text_color(if active {
                    palette.on_accent
                } else {
                    palette.text_secondary
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("imp-fmt-{lbl}")),
                    tr(loc, TextKey::FormatOptionA11y)
                        .replace("{}", lbl)
                        .into(),
                    Surface::AddDialog.base() + 200 + fmt_index as isize,
                    true,
                    move |_, cx| {
                        st_f.update(cx, |s, cx| {
                            s.batch_import_format = fmt;
                            cx.notify();
                        });
                    },
                )
                .child(lbl),
        );
    }

    let batch_body = div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .type_caption()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.readable_secondary())
                .child(tr(loc, TextKey::BatchPatternLabel)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .h(px(32.))
                        .px_3()
                        .rounded_lg()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .items_center()
                        .track_focus(&crate::a11y::frame_handle(cx, batch_input))
                        .focus(move |style| crate::a11y::focus_ring_style(style, palette))
                        .child(Input::new(batch_input).appearance(false)),
                )
                .child(
                    div()
                        .h(px(32.))
                        .px_3()
                        .rounded_lg()
                        .bg(palette.surface_elevated)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .items_center()
                        .type_caption()
                        .text_color(palette.text)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-expand-batch",
                            true,
                            move |_, cx| {
                                let pattern = batch_for_expand.read(cx).value().to_string();
                                if !pattern.trim().is_empty() {
                                    ipc_expand.send(DaemonCommand::ExpandBatchUrls { pattern });
                                }
                            },
                        )
                        .child(tr(loc, TextKey::ExpandPreview)),
                )
                .children((!batch_expanded.is_empty()).then(|| {
                    let urls = batch_expanded.clone();
                    div()
                        .h(px(32.))
                        .px_3()
                        .rounded_lg()
                        .bg(palette.accent)
                        .flex()
                        .items_center()
                        .type_caption()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.on_accent)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-queue-batch",
                            true,
                            move |_, cx| {
                                let (connections, start_immediately, queue_id) = {
                                    let s = st_queue_batch.read(cx);
                                    if s.add_batch_submitting {
                                        return;
                                    }
                                    (
                                        s.add_connections,
                                        s.add_start_immediately,
                                        s.add_queue_id.clone(),
                                    )
                                };
                                st_queue_batch.update(cx, |s, cx| {
                                    s.add_batch_submitting = true;
                                    cx.notify();
                                });
                                ipc_queue_batch.send(DaemonCommand::AddBatchDownloads(
                                    BatchAddRequest {
                                        urls: urls.clone(),
                                        save_dir: None,
                                        category: None,
                                        connections: Some(connections),
                                        start_immediately,
                                        queue_id,
                                    },
                                ));
                            },
                        )
                        .child(format!(
                            "{} ({})",
                            tr(loc, TextKey::AddBatchBtn),
                            batch_expanded.len()
                        ))
                })),
        )
        .children((!batch_expanded.is_empty()).then(|| {
            div()
                .p_2()
                .rounded_lg()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border_subtle)
                .font_family(FONT_MONO)
                .type_caption()
                .text_color(palette.readable_secondary())
                .child(
                    batch_expanded
                        .iter()
                        .take(4)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
        }))
        .child(
            div()
                .pt_2()
                .border_t_1()
                .border_color(palette.border_subtle)
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .type_caption()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.readable_secondary())
                        .child(tr(loc, TextKey::ImportExportLabel)),
                )
                .child(fmt_pills),
        )
        .child(
            div()
                .h(px(72.))
                .p_2()
                .rounded_lg()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border)
                .track_focus(&crate::a11y::frame_handle(cx, import_input))
                .focus(move |style| crate::a11y::focus_ring_style(style, palette))
                .child(Input::new(import_input).appearance(false)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .rounded_lg()
                        .bg(palette.accent)
                        .cursor_pointer()
                        .type_caption()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.on_accent)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-import-list",
                            true,
                            move |_, cx| {
                                let content = import_for_send.read(cx).value().to_string();
                                if content.trim().is_empty() {
                                    return;
                                }
                                let (format, queue_id, start_immediately) = {
                                    let s = st_import.read(cx);
                                    if s.add_batch_submitting {
                                        return;
                                    }
                                    (
                                        s.batch_import_format,
                                        s.add_queue_id.clone(),
                                        s.add_start_immediately,
                                    )
                                };
                                st_import.update(cx, |s, cx| {
                                    s.add_batch_submitting = true;
                                    cx.notify();
                                });
                                ipc_import.send(DaemonCommand::ImportDownloads {
                                    format,
                                    content,
                                    save_dir: None,
                                    queue_id,
                                    start_immediately,
                                });
                            },
                        )
                        .child(tr(loc, TextKey::ImportBtn)),
                )
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .rounded_lg()
                        .bg(palette.surface_elevated)
                        .border_1()
                        .border_color(palette.border)
                        .cursor_pointer()
                        .type_caption()
                        .text_color(palette.text)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-export-json",
                            true,
                            move |_, _| {
                                ipc_exp_json.send(DaemonCommand::ExportDownloads {
                                    format: DownloadListFormat::Json,
                                    ids: None,
                                });
                            },
                        )
                        .child(tr(loc, TextKey::ExportJsonBtn)),
                )
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .rounded_lg()
                        .bg(palette.surface_elevated)
                        .border_1()
                        .border_color(palette.border)
                        .cursor_pointer()
                        .type_caption()
                        .text_color(palette.text)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-export-txt",
                            true,
                            move |_, _| {
                                ipc_exp_txt.send(DaemonCommand::ExportDownloads {
                                    format: DownloadListFormat::Txt,
                                    ids: None,
                                });
                            },
                        )
                        .child(tr(loc, TextKey::ExportTxtBtn)),
                ),
        )
        .when_some(export_text, |this, txt| {
            this.child(
                div()
                    .p_2()
                    .max_h(px(72.))
                    .overflow_hidden()
                    .rounded_lg()
                    .bg(palette.bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .font_family(FONT_MONO)
                    .type_caption()
                    .text_color(palette.readable_secondary())
                    .child(txt),
            )
        });

    Some(
        div()
            .id("add-modal-backdrop")
            .absolute()
            .inset_0()
            .p_6()
            .bg(palette.scrim())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                st_backdrop.update(cx, |s, cx| {
                    s.show_add_modal = false;
                    cx.notify();
                });
            })
            .child(
                div()
                    .id("add-dialog-card")
                    .w(px(620.))
                    .max_w_full()
                    // Frame shared with the queue/grabber dialogs: the body scrolls and the
                    // footer can never be pushed off a short window. Capped against the
                    // backdrop (not just 620px) so a 660x600 window still fits whole.
                    .max_h(relative(1.))
                    .min_h_0()
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Header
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
                                    .items_center()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .w(px(28.))
                                            .h(px(28.))
                                            .rounded_lg()
                                            .bg(palette.accent_soft)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(app_icon(
                                                AppIcon::Plus,
                                                15.0,
                                                palette.accent_text,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .type_body_strong()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(palette.text)
                                                    .child(tr(loc, TextKey::AddDownloadTitle)),
                                            )
                                            .child(
                                                div()
                                                    .type_caption()
                                                    .text_color(palette.readable_secondary())
                                                    .child(tr(loc, TextKey::AddDownloadSubtitle)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .type_caption()
                                            .bg(if active_tab == AddModalTab::Single {
                                                palette.accent_soft
                                            } else {
                                                palette.bg
                                            })
                                            .text_color(if active_tab == AddModalTab::Single {
                                                palette.accent_text
                                            } else {
                                                palette.readable_secondary()
                                            })
                                            .a11y(
                                                state,
                                                cx,
                                                loc,
                                                palette,
                                                "add-tab-single",
                                                true,
                                                move |_, cx| {
                                                    tab_single_st.update(cx, |s, cx| {
                                                        s.add_modal_tab = AddModalTab::Single;
                                                        cx.notify();
                                                    });
                                                },
                                            )
                                            .child(tr(loc, TextKey::TabSingleUrl)),
                                    )
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .type_caption()
                                            .bg(if active_tab == AddModalTab::Batch {
                                                palette.accent_soft
                                            } else {
                                                palette.bg
                                            })
                                            .text_color(if active_tab == AddModalTab::Batch {
                                                palette.accent_text
                                            } else {
                                                palette.readable_secondary()
                                            })
                                            .a11y(
                                                state,
                                                cx,
                                                loc,
                                                palette,
                                                "add-tab-batch",
                                                true,
                                                move |_, cx| {
                                                    tab_batch_st.update(cx, |s, cx| {
                                                        s.add_modal_tab = AddModalTab::Batch;
                                                        cx.notify();
                                                    });
                                                },
                                            )
                                            .child(tr(loc, TextKey::TabBatchImport)),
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
                                            .a11y(
                                                state,
                                                cx,
                                                loc,
                                                palette,
                                                "close-add-modal-x",
                                                true,
                                                move |_, cx| {
                                                    st_close_x.update(cx, |s, cx| {
                                                        s.show_add_modal = false;
                                                        cx.notify();
                                                    });
                                                },
                                            )
                                            .child(app_icon(
                                                AppIcon::Close,
                                                ICON_SM,
                                                palette.text_muted,
                                            )),
                                    ),
                            ),
                    )
                    // Body (scrolls; the header and footer stay pinned)
                    .child(
                        div()
                            .id("add-modal-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_5()
                            .flex()
                            .flex_col()
                            .gap_3p5()
                            .child(if active_tab == AddModalTab::Single {
                                single_body.into_any_element()
                            } else {
                                batch_body.into_any_element()
                            })
                            .children(match active_tab {
                                AddModalTab::Batch => {
                                    err.map(|msg| form_error_row(state, cx, msg, loc, palette))
                                }
                                AddModalTab::Single => None,
                            }),
                    )
                    // Footer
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
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .cursor_pointer()
                                    .type_caption()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.readable_secondary())
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "cancel-add-btn",
                                        true,
                                        move |_, cx| {
                                            st_close_btn.update(cx, |s, cx| {
                                                s.show_add_modal = false;
                                                cx.notify();
                                            });
                                        },
                                    )
                                    .child(tr(loc, TextKey::Cancel)),
                            )
                            .children((active_tab == AddModalTab::Single).then(|| {
                                let button = div()
                                    .px_4()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(if can_submit {
                                        palette.accent
                                    } else {
                                        palette.disabled_bg()
                                    })
                                    .border_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .type_caption()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if can_submit {
                                        palette.on_accent
                                    } else {
                                        palette.disabled_fg()
                                    })
                                    .child(app_icon(
                                        AppIcon::ArrowDown,
                                        13.0,
                                        if can_submit {
                                            palette.on_accent
                                        } else {
                                            palette.disabled_fg()
                                        },
                                    ))
                                    .child(tr(loc, TextKey::Download));
                                if !can_submit {
                                    return button.id("submit-download");
                                }
                                button.hover(move |s| s.bg(palette.accent_hover)).a11y(
                                    state,
                                    cx,
                                    loc,
                                    palette,
                                    "submit-download",
                                    true,
                                    move |_, cx| {
                                        if st_submit.read(cx).add_submitting {
                                            return;
                                        }
                                        let url =
                                            url_for_submit.read(cx).value().trim().to_string();
                                        if !form_fields::is_valid_download_url(&url) {
                                            st_submit.update(cx, |s, cx| {
                                                let loc = s.locale();
                                                s.add_error = Some(
                                                    tr(loc, TextKey::InvalidUrlInline).to_string(),
                                                );
                                                cx.notify();
                                            });
                                            return;
                                        }
                                        let filename =
                                            filename_for_submit.read(cx).value().trim().to_string();
                                        let dir =
                                            dir_for_submit.read(cx).value().trim().to_string();
                                        let save_dir_dirty =
                                            st_submit.read(cx).add_save_dir_dirty;
                                        let save_dir_default = st_submit
                                            .read(cx)
                                            .add_save_dir_default
                                            .clone();
                                        let note =
                                            note_for_submit.read(cx).value().trim().to_string();
                                        let expected_sha =
                                            sha_for_submit.read(cx).value().trim().to_string();
                                        if !expected_sha.is_empty()
                                            && !form_fields::is_valid_sha256_hex(&expected_sha)
                                        {
                                            st_submit.update(cx, |s, cx| {
                                                let loc = s.locale();
                                                s.add_error = Some(
                                                    tr(loc, TextKey::ExpectedSha256Invalid)
                                                        .to_string(),
                                                );
                                                cx.notify();
                                            });
                                            return;
                                        }
                                        let expected_sha256 =
                                            (!expected_sha.is_empty()).then_some(expected_sha);
                                        // Claim the single in-flight submit; repeated clicks/Enter
                                        // are ignored until its Ack/Error arrives.
                                        let claimed = st_submit.update(cx, |s, cx| {
                                            if s.add_submitting {
                                                return None;
                                            }
                                            // Media only when a media probe answered for this
                                            // exact address; a stale result for an older URL
                                            // cannot leak in.
                                            let task_kind = s.add_task_kind(&url);
                                            let request = (
                                                task_kind,
                                                s.add_connections,
                                                s.add_category,
                                                s.add_start_immediately,
                                                s.add_queue_id.clone(),
                                                s.add_client_profile.clone(),
                                            );
                                            s.add_submitting = true;
                                            s.add_error = None;
                                            cx.notify();
                                            Some(request)
                                        });
                                        let Some((
                                            task_kind,
                                            connections,
                                            category,
                                            start_immediately,
                                            queue_id,
                                            client_profile,
                                        )) = claimed
                                        else {
                                            return;
                                        };
                                        ipc_submit.send_correlated(
                                            RequestKind::AddDownload,
                                            0,
                                            DaemonCommand::AddDownload(
                                            AddDownloadRequest {
                                                url,
                                                filename_hint: (!filename.is_empty())
                                                    .then_some(filename),
                                                // An untouched auto-filled folder lets the
                                                // daemon's category rules pick the folder; a
                                                // retyped or picked folder is explicit.
                                                save_dir: (!dir.is_empty()
                                                    && (save_dir_dirty
                                                        || dir != save_dir_default.trim()))
                                                    .then(|| PathBuf::from(&dir)),
                                                capture: None,
                                                note: (!note.is_empty()).then_some(note),
                                                headers: BTreeMap::new(),
                                                cookies: None,
                                                referrer: None,
                                                user_agent: None,
                                                connections: Some(connections),
                                                category,
                                                start_immediately,
                                                confirm_in_ui: false,
                                                bulk_confirmed: false,
                                                task_kind,
                                                expected_sha256,
                                                queue_id,
                                                client_profile,
                                            },
                                            ),
                                        );
                                    })
                            })),
                    ),
            ),
    )
}

/// Error surface shared by both tabs; keeps the raw daemon text a click away.
fn form_error_row(
    state: &Entity<AppState>,
    cx: &App,
    msg: String,
    loc: crate::i18n::Locale,
    palette: AppPalette,
) -> Div {
    let copy_raw = msg.clone();
    div()
        .px_3()
        .py_2()
        .rounded_lg()
        .bg(palette.bg)
        .border_1()
        .border_color(palette.danger)
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .type_caption()
                .text_color(palette.danger)
                .child(crate::errors::explain_error(&msg, loc).summary),
        )
        .child(
            div()
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .rounded_md()
                .border_1()
                .border_color(palette.border)
                .cursor_pointer()
                .type_caption()
                .text_color(palette.readable_secondary())
                .a11y(
                    state,
                    cx,
                    loc,
                    palette,
                    "add-error-copy",
                    true,
                    move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_raw.clone()));
                    },
                )
                .child(tr(loc, TextKey::CopyDetailsBtn)),
        )
}

fn media_opt_chip(
    state: &Entity<AppState>,
    cx: &App,
    palette: AppPalette,
    offset: isize,
    id: &'static str,
    label: &'static str,
    active: bool,
    on_activate: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .px_2()
        .py_0p5()
        .rounded_md()
        .cursor_pointer()
        .type_caption()
        .bg(if active {
            palette.accent_soft
        } else {
            palette.surface
        })
        .border_1()
        .border_color(if active {
            palette.accent
        } else {
            palette.border
        })
        .text_color(if active {
            palette.accent_text
        } else {
            palette.readable_secondary()
        })
        .a11y_dyn(
            state,
            cx,
            palette,
            SharedString::from(id),
            label.into(),
            Surface::AddDialog.base() + offset,
            true,
            on_activate,
        )
        .child(label)
}

trait WhenSomeExt: Sized {
    fn when_some<T>(self, opt: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self {
        match opt {
            Some(v) => f(self, v),
            None => self,
        }
    }
}
impl WhenSomeExt for Div {}

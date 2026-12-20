use crate::a11y::{ControlExt, Surface};
use crate::errors::{ErrorAction, explain_error};
use crate::i18n::{TextKey, tr};
use crate::icons::{AppIcon, ICON_SM, app_icon};
use crate::ipc_client::IpcClient;
use crate::state::{AppState, EditDestructiveAction};
use crate::theme::{AppPalette, FONT_MONO, TypographyExt, format_bytes};
use crate::views::form_fields;
use crate::views::settings::prism_toggle;
use gpui::*;
use gpui_component::input::{Input, InputState};
use magicdown_protocol::{DaemonCommand, UpdateDownloadRequest, parse_header_text};

fn labeled_input(
    cx: &App,
    palette: AppPalette,
    label: &'static str,
    input: &Entity<InputState>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .type_caption()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.readable_secondary())
                .child(label),
        )
        .child(
            crate::a11y::input_frame(
                cx,
                palette,
                input,
                div()
                    .h(px(32.))
                    .px_2p5()
                    .rounded_md()
                    .bg(palette.bg)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .items_center(),
            )
            .child(Input::new(input).appearance(false)),
        )
}

/// Inline confirm row for a destructive edit switch: one extra click, no modal chain.
fn destructive_confirm(
    state: &Entity<AppState>,
    cx: &App,
    id: &'static str,
    warning: String,
    loc: crate::i18n::Locale,
    palette: AppPalette,
    confirm_offset: isize,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .px_2p5()
        .py_2()
        .rounded_lg()
        .bg(palette.bg)
        .border_1()
        .border_color(palette.danger)
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .type_caption()
                .text_color(palette.danger)
                .child(warning),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap_2()
                .child(
                    div()
                        .px_2p5()
                        .py_0p5()
                        .rounded_md()
                        .border_1()
                        .border_color(palette.border)
                        .cursor_pointer()
                        .type_caption()
                        .text_color(palette.readable_secondary())
                        .a11y_dyn(
                            state,
                            cx,
                            palette,
                            SharedString::from(format!("{id}-cancel")),
                            tr(loc, TextKey::Cancel).into(),
                            Surface::EditDialog.base() + confirm_offset,
                            true,
                            on_cancel,
                        )
                        .child(tr(loc, TextKey::Cancel)),
                )
                .child(
                    div()
                        .px_2p5()
                        .py_0p5()
                        .rounded_md()
                        .bg(palette.danger)
                        .cursor_pointer()
                        .type_caption()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.on_accent)
                        .a11y_dyn(
                            state,
                            cx,
                            palette,
                            SharedString::from(id),
                            tr(loc, TextKey::ConfirmBtn).into(),
                            Surface::EditDialog.base() + confirm_offset + 10,
                            true,
                            on_confirm,
                        )
                        .child(tr(loc, TextKey::ConfirmBtn)),
                ),
        )
}

/// Builds the `UpdateDownload` request for the edit modal. Fields the user did not edit are
/// sent as `None` ("keep stored"), so a save can never clear stored UA, Referer or extra headers
/// just because the field was only pre-filled (or details arrived after the modal opened).
#[allow(clippy::too_many_arguments)]
pub fn build_edit_update_request(
    id: String,
    url: String,
    headers_text: &str,
    user_agent: &str,
    referrer: &str,
    cookie: &str,
    reset_progress: bool,
    clear_cookies: bool,
    clear_headers: bool,
    dirty_mask: u8,
) -> UpdateDownloadRequest {
    let headers_dirty = dirty_mask & 0b0000_0010 != 0;
    let user_agent_dirty = dirty_mask & 0b0000_0100 != 0;
    let referrer_dirty = dirty_mask & 0b0000_1000 != 0;
    let cookie_dirty = dirty_mask & 0b0001_0000 != 0;
    let headers = parse_header_text(headers_text);
    let cookie = cookie.trim().to_string();
    UpdateDownloadRequest {
        id,
        url: Some(url.trim().to_string()),
        headers: if clear_headers {
            None
        } else if headers_dirty && !headers.is_empty() {
            Some(headers)
        } else {
            None
        },
        clear_headers,
        // Tri-state: Some("") clears, Some(value) replaces, None keeps the stored value.
        user_agent: user_agent_dirty.then(|| user_agent.trim().to_string()),
        referrer: referrer_dirty.then(|| referrer.trim().to_string()),
        cookies: if clear_cookies {
            Some(String::new())
        } else if cookie_dirty && !cookie.is_empty() {
            Some(cookie)
        } else {
            None
        },
        proxy: None,
        reset_progress,
        client_profile: None,
    }
}

pub fn render_edit_modal(
    state: &Entity<AppState>,
    edit_prefill: &crate::state::EditPrefillState,
    url_input: Option<&Entity<InputState>>,
    headers_input: Option<&Entity<InputState>>,
    user_agent_input: Option<&Entity<InputState>>,
    referrer_input: Option<&Entity<InputState>>,
    cookies_input: Option<&Entity<InputState>>,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> Option<impl IntoElement> {
    let st = state.read(cx);
    if !st.show_edit_modal {
        return None;
    }
    let url_input = url_input?;
    let headers_input = headers_input?;
    let user_agent_input = user_agent_input?;
    let referrer_input = referrer_input?;
    let cookies_input = cookies_input?;
    let loc = st.locale();
    let error = st.edit_error.clone();
    let reset = st.edit_reset_progress;
    let clear_cookies = st.edit_clear_cookies;
    let clear_headers = st.edit_clear_headers;
    let ready = st.edit_details_ready;
    let edit_id = st.edit_id.clone();
    let armed = st.edit_confirm;
    let dirty_mask = edit_prefill.dirty_mask();
    let downloaded = edit_id
        .as_deref()
        .and_then(|id| st.downloads().iter().find(|dl| dl.id == id))
        .map(|dl| dl.downloaded_bytes)
        .unwrap_or(0);
    // Live value for the shared URL field's inline validation (the shell repaints on every
    // keystroke in this input, see `ensure_edit_inputs`).
    let url_value = url_input.read(cx).value().to_string();

    let st_close = state.clone();
    let st_backdrop = state.clone();
    let st_cancel = state.clone();
    let st_toggle = state.clone();
    let st_cookie_toggle = state.clone();
    let st_headers_toggle = state.clone();
    let st_reset_confirm = state.clone();
    let st_cookie_confirm = state.clone();
    let st_headers_confirm = state.clone();
    let st_confirm_cancel = state.clone();
    let st_restart = state.clone();
    let st_save = state.clone();
    let url_for_save = url_input.clone();
    let headers_for_save = headers_input.clone();
    let ua_for_save = user_agent_input.clone();
    let ref_for_save = referrer_input.clone();
    let cookie_for_save = cookies_input.clone();
    let ipc_save = ipc.clone();
    let id_for_save = edit_id.clone();

    Some(
        div()
            .id("edit-backdrop")
            .absolute()
            .inset_0()
            .p_6()
            .bg(palette.scrim())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                st_backdrop.update(cx, |s, cx| {
                    s.show_edit_modal = false;
                    cx.notify();
                });
            })
            .child(
                div()
                    .id("edit-modal")
                    .w(px(560.))
                    .max_w_full()
                    .max_h(relative(1.))
                    .min_h_0()
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    // Without this the backdrop's mousedown fires first and closes the modal
                    // on any click inside the card (including the confirm rows).
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .type_body_strong()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text)
                                    .child(tr(loc, TextKey::EditDownload)),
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
                                        "edit-close",
                                        true,
                                        move |_, cx| {
                                            st_close.update(cx, |s, cx| {
                                                s.show_edit_modal = false;
                                                cx.notify();
                                            });
                                        },
                                    )
                                    .child(app_icon(AppIcon::Close, ICON_SM, palette.text_muted)),
                            ),
                    )
                    // Scrollable body: fields and inline confirms scroll under the fixed
                    // header/footer when the window is short (600 px min height).
                    .child(
                        div()
                            .id("edit-modal-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(form_fields::url_field(
                        cx,
                        loc,
                        palette,
                        TextKey::EditUrlLabel,
                        url_input,
                        &url_value,
                        false,
                        false,
                        None,
                    ))
                    .child(labeled_input(cx, palette, "User-Agent", user_agent_input))
                    .child(labeled_input(cx, palette, "Referer", referrer_input))
                    .child(labeled_input(cx, palette, "Cookie", cookies_input))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .type_caption()
                                    .text_color(palette.readable_secondary())
                                    .child(tr(loc, TextKey::ClearCookiesLabel)),
                            )
                            .child(prism_toggle(
                                state,
                                cx,
                                "edit-clear-cookies",
                                clear_cookies,
                                palette,
                                move |_, cx| {
                                    st_cookie_toggle.update(cx, |s, cx| {
                                        s.request_edit_destructive(
                                            EditDestructiveAction::ClearCookies,
                                        );
                                        cx.notify();
                                    });
                                },
                            )),
                    )
                    .children(
                        (armed == Some(EditDestructiveAction::ClearCookies)).then(|| {
                            destructive_confirm(
                                state,
                                cx,
                                "edit-clear-cookies-confirm",
                                tr(loc, TextKey::ClearCookiesWarn).to_string(),
                                loc,
                                palette,
                                500,
                                {
                                    let st = st_cookie_confirm.clone();
                                    move |_, cx| {
                                        st.update(cx, |s, cx| {
                                            s.confirm_edit_destructive(
                                                EditDestructiveAction::ClearCookies,
                                            );
                                            cx.notify();
                                        });
                                    }
                                },
                                {
                                    let st = st_confirm_cancel.clone();
                                    move |_, cx| {
                                        st.update(cx, |s, cx| {
                                            s.cancel_edit_destructive();
                                            cx.notify();
                                        });
                                    }
                                },
                            )
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .type_caption()
                                    .text_color(palette.readable_secondary())
                                    .child(tr(loc, TextKey::ClearHeadersLabel)),
                            )
                            .child(prism_toggle(
                                state,
                                cx,
                                "edit-clear-headers",
                                clear_headers,
                                palette,
                                move |_, cx| {
                                    st_headers_toggle.update(cx, |s, cx| {
                                        s.request_edit_destructive(
                                            EditDestructiveAction::ClearHeaders,
                                        );
                                        cx.notify();
                                    });
                                },
                            )),
                    )
                    .children(
                        (armed == Some(EditDestructiveAction::ClearHeaders)).then(|| {
                            destructive_confirm(
                                state,
                                cx,
                                "edit-clear-headers-confirm",
                                tr(loc, TextKey::ClearHeadersWarn).to_string(),
                                loc,
                                palette,
                                520,
                                {
                                    let st = st_headers_confirm.clone();
                                    move |_, cx| {
                                        st.update(cx, |s, cx| {
                                            s.confirm_edit_destructive(
                                                EditDestructiveAction::ClearHeaders,
                                            );
                                            cx.notify();
                                        });
                                    }
                                },
                                {
                                    let st = st_confirm_cancel.clone();
                                    move |_, cx| {
                                        st.update(cx, |s, cx| {
                                            s.cancel_edit_destructive();
                                            cx.notify();
                                        });
                                    }
                                },
                            )
                        }),
                    )
                    .child(labeled_input(
                        cx,
                        palette,
                        tr(loc, TextKey::EditHeadersLabel),
                        headers_input,
                    ))
                    .child(
                        div()
                            .type_caption()
                            .text_color(palette.readable_secondary())
                            .font_family(FONT_MONO)
                            .child(tr(loc, TextKey::EditHeadersHint)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .type_body_strong()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.text)
                                            .child(tr(loc, TextKey::EditResetLabel)),
                                    )
                                    .child(
                                        div()
                                            .type_caption()
                                            .text_color(palette.readable_secondary())
                                            .child(tr(loc, TextKey::EditResetDesc)),
                                    ),
                            )
                            .child(prism_toggle(
                                state,
                                cx,
                                "edit-reset",
                                reset,
                                palette,
                                move |_, cx| {
                                    st_toggle.update(cx, |s, cx| {
                                        s.request_edit_destructive(
                                            EditDestructiveAction::ResetProgress,
                                        );
                                        cx.notify();
                                    });
                                },
                            )),
                    )
                    .children(
                        (armed == Some(EditDestructiveAction::ResetProgress)).then(|| {
                            // Names the loss: the bytes already on disk restart from zero.
                            let warning = format!(
                                "{} {} {}",
                                tr(loc, TextKey::EditResetWarnPrefix),
                                format_bytes(downloaded),
                                tr(loc, TextKey::EditResetWarnSuffix)
                            );
                            destructive_confirm(
                                state,
                                cx,
                                "edit-reset-confirm",
                                warning,
                                loc,
                                palette,
                                540,
                                {
                                    let st = st_reset_confirm.clone();
                                    move |_, cx| {
                                        st.update(cx, |s, cx| {
                                            s.confirm_edit_destructive(
                                                EditDestructiveAction::ResetProgress,
                                            );
                                            cx.notify();
                                        });
                                    }
                                },
                                {
                                    let st = st_confirm_cancel.clone();
                                    move |_, cx| {
                                        st.update(cx, |s, cx| {
                                            s.cancel_edit_destructive();
                                            cx.notify();
                                        });
                                    }
                                },
                            )
                        }),
                    )
                    .children((!ready).then(|| {
                        div()
                            .type_caption()
                            .text_color(palette.readable_secondary())
                            .child(tr(loc, TextKey::EditDetailsLoading))
                    }))
                    .children(error.map(|msg| {
                        let explained = explain_error(&msg, loc);
                        let copy_raw = explained.raw.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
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
                                            .child(explained.summary),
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
                                                "edit-error-copy",
                                                true,
                                                move |_, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(copy_raw.clone()),
                                                    );
                                                },
                                            )
                                            .child(tr(loc, TextKey::CopyDetailsBtn)),
                                    ),
                            )
                            .children((explained.action == ErrorAction::RestartFromZero).then(
                                || {
                                    let st = st_restart.clone();
                                    div()
                                        .px_3()
                                        .py_1()
                                        .rounded_md()
                                        .bg(palette.danger)
                                        .type_caption()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(palette.on_accent)
                                        .a11y(
                                            state,
                                            cx,
                                            loc,
                                            palette,
                                            "edit-restart-download",
                                            true,
                                            move |_, cx| {
                                                st.update(cx, |s, cx| {
                                                    // The explicit click is the confirmation.
                                                    s.edit_reset_progress = true;
                                                    s.edit_confirm = None;
                                                    s.edit_error = None;
                                                    cx.notify();
                                                });
                                            },
                                        )
                                        .child(tr(loc, TextKey::ErrRestartAction))
                                },
                            ))
                    })))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .type_caption()
                                    .text_color(palette.readable_secondary())
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "edit-cancel",
                                        true,
                                        move |_, cx| {
                                            st_cancel.update(cx, |s, cx| {
                                                s.show_edit_modal = false;
                                                cx.notify();
                                            });
                                        },
                                    )
                                    .child(tr(loc, TextKey::EditCancel)),
                            )
                            .child(
                                div()
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if ready {
                                        palette.accent
                                    } else {
                                        palette.disabled_bg()
                                    })
                                    .border_1()
                                    .border_color(palette.border)
                                    .type_caption()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if ready {
                                        palette.on_accent
                                    } else {
                                        palette.disabled_fg()
                                    })
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "edit-save",
                                        ready,
                                        move |_, cx| {
                                            if !ready {
                                                return;
                                            }
                                            let Some(id) = &id_for_save else {
                                                return;
                                            };
                                            let url =
                                                url_for_save.read(cx).value().trim().to_string();
                                            if !form_fields::is_valid_download_url(&url) {
                                                st_save.update(cx, |s, cx| {
                                                    s.edit_error =
                                                        Some(tr(loc, TextKey::InvalidUrlInline).to_string());
                                                    cx.notify();
                                                });
                                                return;
                                            }
                                            let headers_text =
                                                headers_for_save.read(cx).value().to_string();
                                            let ua = ua_for_save.read(cx).value().to_string();
                                            let referrer =
                                                ref_for_save.read(cx).value().to_string();
                                            let cookie =
                                                cookie_for_save.read(cx).value().to_string();
                                            let state_now = st_save.read(cx);
                                            let request = build_edit_update_request(
                                                id.clone(),
                                                url,
                                                &headers_text,
                                                &ua,
                                                &referrer,
                                                &cookie,
                                                state_now.edit_reset_progress,
                                                state_now.edit_clear_cookies,
                                                state_now.edit_clear_headers,
                                                dirty_mask,
                                            );
                                            st_save.update(cx, |s, cx| {
                                                s.edit_error = None;
                                                cx.notify();
                                            });
                                            ipc_save
                                                .send(DaemonCommand::UpdateDownload(request));
                                        },
                                    )
                                    .child(tr(loc, TextKey::EditSave)),
                            ),
                    ),
            ),
    )
}

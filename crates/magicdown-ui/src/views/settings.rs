use crate::a11y::{ControlExt, Surface};
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, ICON_MD, ICON_SM, app_icon};
use crate::ipc_client::IpcClient;
use crate::notifications::{NotificationKind, play_notification_sound, show_windows_toast};
use crate::state::{
    AppState, CategoryRuleDraft, SettingsTab, generate_category_rule_id,
};
use crate::theme::{AppPalette, FONT_MONO, TypographyExt, format_speed};
use crate::views::{tail_chars, truncate_chars};
use gpui::*;
use gpui_component::input::{Input, InputState};
use magicdown_protocol::{
    AppSettings, BridgeInfo, CHROME_EXTENSION_ID, CategoryPattern, CategoryPatternField,
    CategoryRule, CustomProxyKind, DaemonCommand, DownloadCategory, FIREFOX_EXTENSION_ID,
    LocaleMode, MediaToolInfo, MediaToolKind, MediaToolSource, MediaToolsStatus, PROTOCOL_VERSION,
    ProxyMode, SUPPORTED_CLIENT_PROFILES, ThemeMode,
};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct ProxyInputs<'a> {
    pub pac_url: &'a Entity<InputState>,
    pub host_port: &'a Entity<InputState>,
    pub username: &'a Entity<InputState>,
    pub password: &'a Entity<InputState>,
    pub aria2_port: Option<&'a Entity<InputState>>,
    pub aria2_token: Option<&'a Entity<InputState>>,
}

/// Text inputs owned by the shell for the category-rule editor.
#[derive(Clone, Copy)]
pub struct CategoryRuleInputs<'a> {
    pub name: Option<&'a Entity<InputState>>,
    pub patterns: &'a [Entity<InputState>],
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Helper to apply a setting mutation optimistically in UI state AND persist via daemon IPC.
fn apply_setting_update(
    state: &Entity<AppState>,
    ipc: &IpcClient,
    cx: &mut App,
    mutate: impl FnOnce(&mut AppSettings),
) {
    let mut updated = None;
    state.update(cx, |s, cx| {
        mutate(&mut s.settings);
        updated = Some(s.settings.clone());
        cx.notify();
    });
    if let Some(next) = updated {
        ipc.send(DaemonCommand::UpdateSettings(next));
    }
}

/// Prism-style 2-pane Settings dialog (left categorized sidebar + right detail pane).
pub fn render_settings_modal(
    state: &Entity<AppState>,
    proxy_inputs: Option<ProxyInputs<'_>>,
    rule_inputs: Option<CategoryRuleInputs<'_>>,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> Option<impl IntoElement> {
    let st = state.read(cx);
    if !st.show_settings {
        return None;
    }

    let loc = st.locale();
    let active_tab = st.settings_tab;
    let settings = st.settings.clone();
    let bridge = st.bridge_info.clone();
    let connected = st.connected;
    let st_close = state.clone();
    let st_backdrop = state.clone();

    let nav_groups: &[&[(SettingsTab, AppIcon, &str)]] = &[
        &[
            (
                SettingsTab::General,
                AppIcon::Settings,
                tr(loc, TextKey::TabGeneral),
            ),
            (
                SettingsTab::Appearance,
                AppIcon::Palette,
                tr(loc, TextKey::TabAppearance),
            ),
            (
                SettingsTab::Downloads,
                AppIcon::ArrowDown,
                tr(loc, TextKey::TabDownloads),
            ),
            (
                SettingsTab::CategoryRules,
                AppIcon::SlidersHorizontal,
                tr(loc, TextKey::TabCategoryRules),
            ),
            (
                SettingsTab::Connection,
                AppIcon::Globe,
                tr(loc, TextKey::TabConnection),
            ),
            (
                SettingsTab::SpeedAndQueues,
                AppIcon::ChartPie,
                tr(loc, TextKey::TabSpeedAndQueues),
            ),
        ],
        &[
            (
                SettingsTab::BrowserIntegration,
                AppIcon::ExternalLink,
                tr(loc, TextKey::TabBrowserIntegration),
            ),
            (
                SettingsTab::VideoAndStreams,
                AppIcon::Frame,
                tr(loc, TextKey::TabVideoAndStreams),
            ),
        ],
        &[
            (
                SettingsTab::Security,
                AppIcon::TriangleAlert,
                tr(loc, TextKey::TabSecurity),
            ),
            (
                SettingsTab::KeyboardShortcuts,
                AppIcon::SquareTerminal,
                tr(loc, TextKey::TabKeyboardShortcuts),
            ),
            (
                SettingsTab::About,
                AppIcon::Info,
                tr(loc, TextKey::TabAbout),
            ),
        ],
    ];

    let mut sidebar_nav = div().flex().flex_col().gap_1();
    for (g_idx, group) in nav_groups.iter().enumerate() {
        if g_idx > 0 {
            sidebar_nav =
                sidebar_nav.child(div().my_1p5().mx_2().h(px(1.)).bg(palette.border_subtle));
        }
        for &(tab, icon, label) in *group {
            let is_active = active_tab == tab;
            let st_t = state.clone();
            let ipc_t = ipc.clone();
            sidebar_nav = sidebar_nav.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .rounded_lg()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .type_body()
                    .font_weight(if is_active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .bg(if is_active {
                        palette.surface_selected
                    } else {
                        hsla(0., 0., 0., 0.)
                    })
                    .text_color(if is_active {
                        palette.text
                    } else {
                        palette.text_secondary
                    })
                    .hover(move |s| {
                        s.bg(if is_active {
                            palette.surface_selected
                        } else {
                            palette.surface_hover
                        })
                    })
                    .a11y_dyn(
                        state,
                        cx,
                        palette,
                        SharedString::from(format!("stab-{}", tab as u8)),
                        label.into(),
                        Surface::SettingsDialog.base() + tab as u8 as isize,
                        true,
                        move |_, cx| {
                            if tab == SettingsTab::VideoAndStreams {
                                ipc_t.send(DaemonCommand::GetMediaToolsStatus);
                            }
                            st_t.update(cx, |s, cx| {
                                s.settings_tab = tab;
                                cx.notify();
                            });
                        },
                    )
                    .child(app_icon(
                        icon,
                        ICON_SM,
                        if is_active {
                            palette.accent_text
                        } else {
                            palette.text_muted
                        },
                    ))
                    .child(label),
            );
        }
    }

    let content = match active_tab {
        SettingsTab::General => {
            render_general_tab(state, &settings, connected, loc, ipc, palette, cx)
                .into_any_element()
        }
        SettingsTab::Appearance => {
            render_appearance_tab(state, &settings, ipc, palette, cx).into_any_element()
        }
        SettingsTab::Downloads => {
            render_downloads_tab(state, cx, loc, &settings, palette).into_any_element()
        }
        SettingsTab::CategoryRules => render_category_rules_tab(
            state, &settings, rule_inputs, loc, ipc, palette, cx,
        )
        .into_any_element(),
        SettingsTab::Connection => {
            render_connection_tab(state, &settings, proxy_inputs, loc, ipc, palette, cx)
                .into_any_element()
        }
        SettingsTab::SpeedAndQueues => {
            render_speed_tab(state, &settings, ipc, palette, cx).into_any_element()
        }
        SettingsTab::BrowserIntegration => {
            render_browser_tab(state, ipc, bridge.as_ref(), connected, palette, cx)
                .into_any_element()
        }
        SettingsTab::VideoAndStreams => {
            render_video_tab(state, ipc, palette, cx).into_any_element()
        }
        SettingsTab::Security => {
            render_security_tab(state, &settings, loc, ipc, palette, cx).into_any_element()
        }
        SettingsTab::KeyboardShortcuts => render_shortcuts_tab(loc, palette).into_any_element(),
        SettingsTab::About => {
            render_about_tab(state, &settings, loc, ipc, palette, cx).into_any_element()
        }
    };

    Some(
        div()
            .id("settings-backdrop")
            .absolute()
            .inset_0()
            .p_6()
            .bg(palette.scrim())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                st_backdrop.update(cx, |s, cx| {
                    s.close_settings();
                    cx.notify();
                });
            })
            .child(
                div()
                    .id("settings-dialog-card")
                    .w(px(800.))
                    .max_w_full()
                    .h(px(550.))
                    .max_h_full()
                    .rounded_xl()
                    .overflow_hidden()
                    .bg(palette.bg)
                    .border_1()
                    .border_color(palette.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Top Modal Header (explicit rounded_t_xl so top corners are never clipped square)
                    .child(
                        div()
                            .h(px(46.))
                            .px_4()
                            .rounded_t_xl()
                            .bg(palette.sidebar)
                            .border_b_1()
                            .border_color(palette.border)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(app_icon(AppIcon::Settings, 15.0, palette.accent_text))
                                    .child(
                                        div()
                                            .type_body_strong()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text)
                                            .child(tr(loc, TextKey::SettingsTitle)),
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
                                    .a11y(
                                        state,
                                        cx,
                                        loc,
                                        palette,
                                        "close-settings-x",
                                        true,
                                        move |_, cx| {
                                            st_close.update(cx, |s, cx| {
                                                s.close_settings();
                                                cx.notify();
                                            });
                                        },
                                    )
                                    .child(app_icon(AppIcon::Close, ICON_SM, palette.text_muted)),
                            ),
                    )
                    // 2-Pane Split Body (explicit rounded_bl_xl / rounded_br_xl on bottom panes)
                    .child(
                        div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            // Left Settings Sidebar
                            .child(
                                div()
                                    .w(px(206.))
                                    .flex_shrink_0()
                                    .h_full()
                                    .rounded_bl_xl()
                                    .bg(palette.sidebar)
                                    .border_r_1()
                                    .border_color(palette.border)
                                    .p_3()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(sidebar_nav),
                            )
                            // Right Content Pane (explicitly capped to 800 - 206 = 594px so scroll children never push past modal border)
                            .child(
                                div()
                                    .id("settings-content-pane")
                                    .flex_1()
                                    .min_w_0()
                                    .max_w(px(594.))
                                    .h_full()
                                    .rounded_br_xl()
                                    .bg(palette.bg)
                                    .p_5()
                                    .overflow_y_scroll()
                                    .overflow_x_hidden()
                                    .flex()
                                    .flex_col()
                                    .child(content),
                            ),
                    ),
            ),
    )
}

fn tab_header(
    title: &'static str,
    subtitle: &'static str,
    palette: AppPalette,
) -> impl IntoElement {
    div()
        .mb_4()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .type_title()
                .font_weight(FontWeight::BOLD)
                .text_color(palette.text)
                .child(title),
        )
        .child(
            div()
                .type_body()
                .text_color(palette.readable_secondary())
                .child(subtitle),
        )
}

fn section_label(label: &'static str, palette: AppPalette) -> impl IntoElement {
    div()
        .mb_2()
        .type_body()
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.readable_secondary())
        .child(label)
}

fn card_box(palette: AppPalette) -> Div {
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded_xl()
        .bg(palette.surface)
        .border_1()
        .border_color(palette.border)
        .px_4()
        .py_1()
        .flex()
        .flex_col()
}

fn setting_row(
    label: &'static str,
    subtitle: Option<&str>,
    divider: bool,
    palette: AppPalette,
    control: impl IntoElement,
) -> impl IntoElement {
    let mut row = div()
        .w_full()
        .min_w_0()
        .py_2p5()
        .flex()
        .items_center()
        .justify_between()
        .gap_3();
    if divider {
        row = row.border_b_1().border_color(palette.border_subtle);
    }

    let mut left = div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .w_full()
                .type_body_strong()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .whitespace_normal()
                .child(label),
        );
    if let Some(sub) = subtitle {
        left = left.child(
            div()
                .w_full()
                .type_body()
                .text_color(palette.readable_secondary())
                .whitespace_normal()
                .child(sub.to_string()),
        );
    }

    row.child(left).child(div().flex_shrink_0().child(control))
}

fn render_general_tab(
    state: &Entity<AppState>,
    settings: &AppSettings,
    connected: bool,
    loc: Locale,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st1 = state.clone();
    let ipc1 = ipc.clone();
    let st2 = state.clone();
    let ipc2 = ipc.clone();
    let st3 = state.clone();
    let ipc3 = ipc.clone();
    let st_clip_mon = state.clone();
    let ipc_clip_mon = ipc.clone();
    let st_toast = state.clone();
    let ipc_toast = ipc.clone();
    let st_sound = state.clone();
    let ipc_sound = ipc.clone();
    let st_popup_capture = state.clone();
    let ipc_popup_capture = ipc.clone();
    let st_popup_progress = state.clone();
    let ipc_popup_progress = ipc.clone();
    let st_popup_completion = state.clone();
    let ipc_popup_completion = ipc.clone();
    let st_popup_completion_autohide = state.clone();
    let ipc_popup_completion_autohide = ipc.clone();

    let locales = [
        (LocaleMode::System, TextKey::LanguageAuto),
        (LocaleMode::En, TextKey::LanguageEnglish),
        (LocaleMode::Vi, TextKey::LanguageVietnamese),
    ];
    let mut lang_pills = div().flex().items_center().gap_1p5();
    for (lang_index, (mode, key)) in locales.into_iter().enumerate() {
        let active = settings.locale == mode;
        let st_l = state.clone();
        let ipc_l = ipc.clone();
        lang_pills = lang_pills.child(
            div()
                .px_2p5()
                .py_1()
                .rounded_md()
                .type_body()
                .bg(if active { palette.accent } else { palette.bg })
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
                    SharedString::from(format!("lang-{mode:?}")),
                    tr(loc, key).into(),
                    Surface::SettingsDialog.base() + 200 + lang_index as isize,
                    true,
                    move |_, cx| {
                        apply_setting_update(&st_l, &ipc_l, cx, |s| {
                            s.locale = mode;
                        });
                    },
                )
                .child(tr(loc, key)),
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabGeneral),
            tr(loc, TextKey::GeneralSubtitle),
            palette,
        ))
        .child(section_label(tr(loc, TextKey::LanguageLabel), palette))
        .child(card_box(palette).child(setting_row(
            tr(loc, TextKey::LanguageLabel),
            Some(tr(loc, TextKey::LanguageInstantHint)),
            false,
            palette,
            lang_pills,
        )))
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::StartupCaptureSection), palette))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::AutostartLabel),
                    Some(tr(loc, TextKey::AutostartDesc)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-autostart",
                        settings.autostart_with_windows,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st1, &ipc1, cx, |s| {
                                s.autostart_with_windows = !s.autostart_with_windows;
                            });
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::ConfirmUiLabel),
                    Some(tr(loc, TextKey::ConfirmUiDesc)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-confirm-ui",
                        settings.confirm_in_ui,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st2, &ipc2, cx, |s| {
                                s.confirm_in_ui = !s.confirm_in_ui;
                            });
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::ClipboardPrefillLabel),
                    Some(tr(loc, TextKey::ClipboardPrefillDesc)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-clipboard",
                        settings.clipboard_prefill,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st3, &ipc3, cx, |s| {
                                s.clipboard_prefill = !s.clipboard_prefill;
                            });
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::ClipboardMonitorLabel),
                    Some(tr(loc, TextKey::ClipboardMonitorDesc)),
                    false,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-clip-monitor",
                        settings.clipboard_monitor_enabled,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st_clip_mon, &ipc_clip_mon, cx, |s| {
                                s.clipboard_monitor_enabled = !s.clipboard_monitor_enabled;
                            });
                        },
                    ),
                )),
        )
        .child(div().h(px(14.)))
        .child(section_label(
            tr(loc, TextKey::NotificationsSection),
            palette,
        ))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::ToastNotificationsLabel),
                    Some(tr(loc, TextKey::ToastNotificationsDesc)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-toast-notif",
                        settings.toast_notifications_enabled,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st_toast, &ipc_toast, cx, |s| {
                                s.toast_notifications_enabled = !s.toast_notifications_enabled;
                            });
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::SoundNotificationsLabel),
                    Some(tr(loc, TextKey::SoundNotificationsDesc)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-sound-notif",
                        settings.sound_notifications_enabled,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st_sound, &ipc_sound, cx, |s| {
                                s.sound_notifications_enabled = !s.sound_notifications_enabled;
                            });
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::TestNotificationBtn),
                    Some(tr(loc, TextKey::TestNotificationDesc)),
                    false,
                    palette,
                    div()
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .bg(palette.surface_elevated)
                        .border_1()
                        .border_color(palette.border)
                        .hover(move |s| s.bg(palette.surface_hover))
                        .type_body()
                        .text_color(palette.text)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-test-notif",
                            true,
                            move |_, _| {
                                show_windows_toast(
                                    tr(loc, TextKey::AppName),
                                    tr(loc, TextKey::TestToastBody),
                                    false,
                                    None,
                                );
                                play_notification_sound(NotificationKind::Completed, None);
                            },
                        )
                        .child(tr(loc, TextKey::TestNotificationBtn)),
                )),
        )
        .child(div().h(px(14.)))
        .child(section_label(
            tr(loc, TextKey::SettingsPopupsSection),
            palette,
        ))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::LabelCapturePopup),
                    Some(tr(loc, TextKey::DescCapturePopup)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-popup-capture",
                        settings.capture_popup_enabled,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st_popup_capture, &ipc_popup_capture, cx, |s| {
                                s.capture_popup_enabled = !s.capture_popup_enabled;
                            });
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::LabelProgressPopup),
                    Some(tr(loc, TextKey::DescProgressPopup)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-popup-progress",
                        settings.progress_popup_enabled,
                        palette,
                        move |_, cx| {
                            apply_setting_update(
                                &st_popup_progress,
                                &ipc_popup_progress,
                                cx,
                                |s| {
                                    s.progress_popup_enabled = !s.progress_popup_enabled;
                                },
                            );
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::LabelCompletionPopup),
                    Some(tr(loc, TextKey::DescCompletionPopup)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-popup-completion",
                        settings.completion_popup_enabled,
                        palette,
                        move |_, cx| {
                            apply_setting_update(
                                &st_popup_completion,
                                &ipc_popup_completion,
                                cx,
                                |s| {
                                    s.completion_popup_enabled = !s.completion_popup_enabled;
                                },
                            );
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::LabelCompletionAutoHide),
                    Some(tr(loc, TextKey::DescCompletionAutoHide)),
                    true,
                    palette,
                    prism_toggle(
                        state,
                        cx,
                        "gen-popup-completion-autohide",
                        settings.completion_popup_auto_hide,
                        palette,
                        move |_, cx| {
                            apply_setting_update(
                                &st_popup_completion_autohide,
                                &ipc_popup_completion_autohide,
                                cx,
                                |s| {
                                    s.completion_popup_auto_hide =
                                        !s.completion_popup_auto_hide;
                                },
                            );
                        },
                    ),
                )),
        )
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::DaemonStatusSection), palette))
        .child(card_box(palette).child(setting_row(
            tr(loc, TextKey::BackgroundServiceLabel),
            Some(tr(loc, TextKey::BackgroundServiceDesc)),
            false,
            palette,
            status_pill(
                if connected {
                    tr(loc, TextKey::ConnectedStatus)
                } else {
                    tr(loc, TextKey::OfflineStatus)
                },
                connected,
                palette,
            ),
        )))
}

fn render_appearance_tab(
    state: &Entity<AppState>,
    settings: &AppSettings,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let is_light = settings.theme == ThemeMode::Light;
    let st_dark = state.clone();
    let ipc_dark = ipc.clone();
    let st_light = state.clone();
    let ipc_light = ipc.clone();

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(state.read(cx).locale(), TextKey::TabAppearance),
            tr(state.read(cx).locale(), TextKey::AppearanceSubtitle),
            palette,
        ))
        .child(section_label(tr(state.read(cx).locale(), TextKey::ThemeSection), palette))
        .child(
            div()
                .w_full()
                .flex()
                .gap_3()
                .child(theme_card(
                    state,
                    cx,
                    "theme-card-dark",
                    tr(state.read(cx).locale(), TextKey::ThemeMochaTitle),
                    tr(state.read(cx).locale(), TextKey::ThemeMochaDesc),
                    AppPalette::dark().bg,
                    AppPalette::dark().surface,
                    AppPalette::dark().accent,
                    !is_light,
                    palette,
                    move |_, cx| {
                        apply_setting_update(&st_dark, &ipc_dark, cx, |s| {
                            s.theme = ThemeMode::Dark;
                        });
                    },
                ))
                .child(theme_card(
                    state,
                    cx,
                    "theme-card-light",
                    tr(state.read(cx).locale(), TextKey::ThemeLatteTitle),
                    tr(state.read(cx).locale(), TextKey::ThemeLatteDesc),
                    AppPalette::light().bg,
                    AppPalette::light().surface,
                    AppPalette::light().accent,
                    is_light,
                    palette,
                    move |_, cx| {
                        apply_setting_update(&st_light, &ipc_light, cx, |s| {
                            s.theme = ThemeMode::Light;
                        });
                    },
                )),
        )
}

#[allow(clippy::too_many_arguments)]
fn theme_card(
    state: &Entity<AppState>,
    cx: &App,
    id: &'static str,
    title: &'static str,
    desc: &'static str,
    preview_bg: Hsla,
    preview_card: Hsla,
    preview_accent: Hsla,
    selected: bool,
    palette: AppPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .w(px(266.))
        .p_3()
        .rounded_xl()
        .bg(palette.surface)
        .border_1()
        .border_color(if selected {
            palette.accent
        } else {
            palette.border
        })
        .hover(move |s| s.border_color(palette.accent_hover))
        .a11y(
            state,
            cx,
            state.read(cx).locale(),
            palette,
            id,
            true,
            on_click,
        )
        .flex()
        .flex_col()
        .gap_2p5()
        .child(
            // Mini UI preview swatch
            div()
                .w_full()
                .h(px(64.))
                .rounded_lg()
                .bg(preview_bg)
                .border_1()
                .border_color(palette.border)
                .p_2()
                .flex()
                .gap_2()
                .child(div().w(px(34.)).h_full().rounded_sm().bg(preview_card))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(div().w(px(44.)).h(px(9.)).rounded_sm().bg(preview_accent))
                        .child(div().w_full().h(px(9.)).rounded_sm().bg(preview_card))
                        .child(div().w(px(76.)).h(px(9.)).rounded_sm().bg(preview_card)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .type_body_strong()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text)
                        .child(title),
                )
                .child(status_pill(
                    if selected {
                        tr(state.read(cx).locale(), TextKey::ActiveStatus)
                    } else {
                        tr(state.read(cx).locale(), TextKey::SelectStatus)
                    },
                    selected,
                    palette,
                )),
        )
        .child(
            div()
                .type_body()
                .text_color(palette.readable_secondary())
                .child(desc),
        )
}

fn render_downloads_tab(
    state: &Entity<AppState>,
    cx: &App,
    loc: Locale,
    settings: &AppSettings,
    palette: AppPalette,
) -> impl IntoElement {
    let dir = settings.default_download_dir.clone();
    let dir_str = dir.display().to_string();

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabDownloads),
            tr(loc, TextKey::DownloadsSubtitle),
            palette,
        ))
        .child(section_label(tr(loc, TextKey::StorageLocationSection), palette))
        .child(
            card_box(palette).child(setting_row(
                tr(loc, TextKey::DefaultFolderLabel),
                Some(tr(loc, TextKey::DefaultFolderDesc)),
                false,
                palette,
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(palette.bg)
                            .border_1()
                            .border_color(palette.border)
                            .type_body()
                            .text_color(palette.readable_secondary())
                            .max_w(px(200.))
                            .truncate()
                            .child(dir_str),
                    )
                    .child(
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(palette.surface_elevated)
                            .border_1()
                            .border_color(palette.border)
                            .hover(move |s| s.bg(palette.surface_hover))
                            .type_body()
                            .text_color(palette.text)
                            .a11y(
                                state,
                                cx,
                                loc,
                                palette,
                                "open-dl-folder-btn",
                                true,
                                move |_, _| {
                                    let _ = std::fs::create_dir_all(&dir);
                                    let _ = Command::new("explorer").arg(&dir).spawn();
                                },
                            )
                            .child(tr(loc, TextKey::OpenButton)),
                    ),
            )),
        )
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::StorageSafetySection), palette))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::SparseAllocLabel),
                    Some(tr(loc, TextKey::SparseAllocDesc)),
                    true,
                    palette,
                    status_pill(tr(loc, TextKey::EnabledStatus), true, palette),
                ))
                .child(setting_row(
                    tr(loc, TextKey::AtomicFinalizeLabel),
                    Some(tr(loc, TextKey::AtomicFinalizeDesc)),
                    false,
                    palette,
                    status_pill(tr(loc, TextKey::EnabledStatus), true, palette),
                )),
        )
}

/// Inline validation for one pattern glob in the rule editor.
pub fn category_pattern_error(pattern: &str) -> Option<TextKey> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Some(TextKey::CategoryRulePatternEmpty);
    }
    let trailing = trimmed.chars().rev().take_while(|c| *c == '\\').count();
    if trailing % 2 == 1 {
        return Some(TextKey::CategoryRulePatternInvalid);
    }
    None
}

pub(crate) fn category_rule_is_valid(draft: &CategoryRuleDraft) -> bool {
    !draft.patterns.is_empty()
        && draft
            .patterns
            .iter()
            .all(|p| category_pattern_error(&p.pattern).is_none())
}

fn rule_field_label(loc: Locale, field: CategoryPatternField) -> &'static str {
    match field {
        CategoryPatternField::Url => tr(loc, TextKey::CategoryRuleFieldUrl),
        CategoryPatternField::PageUrl => tr(loc, TextKey::CategoryRuleFieldPageUrl),
        CategoryPatternField::Filename => tr(loc, TextKey::CategoryRuleFieldFilename),
        CategoryPatternField::Extension => tr(loc, TextKey::CategoryRuleFieldExtension),
    }
}

fn rule_summary(rule: &CategoryRule, loc: Locale) -> String {
    rule.patterns
        .iter()
        .map(|p| format!("{}: {}", rule_field_label(loc, p.field), p.pattern))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn rule_action_button(
    state: &Entity<AppState>,
    cx: &App,
    palette: AppPalette,
    id: SharedString,
    label: SharedString,
    tab_index: isize,
    primary: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let child_label = label.clone();
    let bg = if primary {
        palette.accent
    } else {
        palette.surface_elevated
    };
    let hover_bg = if primary {
        palette.accent_hover
    } else {
        palette.surface_hover
    };
    let text_color = if primary {
        palette.on_accent
    } else {
        palette.text_secondary
    };
    div()
        .px_2p5()
        .py_1()
        .rounded_md()
        .bg(bg)
        .border_1()
        .border_color(if primary {
            palette.accent_hover
        } else {
            palette.border
        })
        .hover(move |s| s.bg(hover_bg))
        .whitespace_nowrap()
        .type_caption()
        .font_weight(FontWeight::MEDIUM)
        .text_color(text_color)
        .a11y_dyn(state, cx, palette, id, label, tab_index, true, on_click)
        .child(child_label)
}

fn rule_toggle(
    state: &Entity<AppState>,
    cx: &App,
    palette: AppPalette,
    id: SharedString,
    name: SharedString,
    tab_index: isize,
    checked: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let mut track = div()
        .w(px(38.))
        .h(px(22.))
        .p(px(2.))
        .rounded_full()
        .bg(if checked {
            palette.accent
        } else {
            palette.surface_elevated
        })
        .border_1()
        .border_color(if checked {
            palette.accent_hover
        } else {
            palette.border
        })
        .flex()
        .items_center()
        .justify_end()
        .child(div().w(px(16.)).h(px(16.)).rounded_full().bg(palette.bg));
    if !checked {
        track = track.justify_start();
    }
    div()
        .w(px(38.))
        .h(px(24.))
        .flex()
        .items_center()
        .a11y_dyn(state, cx, palette, id, name, tab_index, true, on_click)
        .child(track)
}

fn render_category_rules_tab(
    state: &Entity<AppState>,
    settings: &AppSettings,
    rule_inputs: Option<CategoryRuleInputs<'_>>,
    loc: Locale,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let rules = settings.category_rules.clone();
    let draft = state.read(cx).rule_editor.clone();
    let base = Surface::SettingsDialog.base() + 2_000;

    let st_add = state.clone();
    let add_btn = rule_action_button(
        state,
        cx,
        palette,
        "rule-add-btn".into(),
        tr(loc, TextKey::CategoryRuleAdd).into(),
        base + 100,
        true,
        move |_, cx| {
            st_add.update(cx, |s, cx| {
                s.open_new_category_rule();
                cx.notify();
            });
        },
    );

    let mut content = div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabCategoryRules),
            tr(loc, TextKey::CategoryRulesSubtitle),
            palette,
        ))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .mb_2()
                .child(section_label(tr(loc, TextKey::CategoryRulesSection), palette))
                .child(add_btn),
        );

    if rules.is_empty() {
        content = content.child(card_box(palette).child(
            div()
                .py_3()
                .type_body()
                .text_color(palette.readable_secondary())
                .whitespace_normal()
                .child(tr(loc, TextKey::CategoryRulesEmpty)),
        ));
    } else {
        for (idx, rule) in rules.iter().enumerate() {
            let (cat_icon, cat_color, cat_tint, _) = crate::theme::category_visual(rule.category, palette);
            let name = if rule.name.trim().is_empty() {
                tr(loc, TextKey::CategoryRuleUnnamed).to_string()
            } else {
                rule.name.clone()
            };
            let summary = rule_summary(rule, loc);

            let st_toggle = state.clone();
            let ipc_toggle = ipc.clone();
            let toggle = rule_toggle(
                state,
                cx,
                palette,
                SharedString::from(format!("rule-toggle-{idx}")),
                tr(loc, TextKey::CategoryRuleEnabledLabel).into(),
                base + 200 + idx as isize * 10,
                rule.enabled,
                move |_, cx| {
                    apply_setting_update(&st_toggle, &ipc_toggle, cx, |s| {
                        if let Some(r) = s.category_rules.get_mut(idx) {
                            r.enabled = !r.enabled;
                        }
                    });
                },
            );

            let st_up = state.clone();
            let ipc_up = ipc.clone();
            let up_btn = rule_action_button(
                state,
                cx,
                palette,
                SharedString::from(format!("rule-up-{idx}")),
                tr(loc, TextKey::CategoryRuleMoveUp).into(),
                base + 201 + idx as isize * 10,
                false,
                move |_, cx| {
                    if idx == 0 {
                        return;
                    }
                    apply_setting_update(&st_up, &ipc_up, cx, move |s| {
                        if idx < s.category_rules.len() {
                            s.category_rules.swap(idx - 1, idx);
                        }
                    });
                },
            );

            let st_down = state.clone();
            let ipc_down = ipc.clone();
            let rule_count = rules.len();
            let down_btn = rule_action_button(
                state,
                cx,
                palette,
                SharedString::from(format!("rule-down-{idx}")),
                tr(loc, TextKey::CategoryRuleMoveDown).into(),
                base + 202 + idx as isize * 10,
                false,
                move |_, cx| {
                    if idx + 1 >= rule_count {
                        return;
                    }
                    apply_setting_update(&st_down, &ipc_down, cx, move |s| {
                        if idx + 1 < s.category_rules.len() {
                            s.category_rules.swap(idx, idx + 1);
                        }
                    });
                },
            );

            let st_edit = state.clone();
            let rule_for_edit = rule.clone();
            let edit_btn = rule_action_button(
                state,
                cx,
                palette,
                SharedString::from(format!("rule-edit-{idx}")),
                tr(loc, TextKey::CategoryRuleEdit).into(),
                base + 203 + idx as isize * 10,
                false,
                move |_, cx| {
                    let rule_for_edit = rule_for_edit.clone();
                    st_edit.update(cx, |s, cx| {
                        s.open_category_rule(&rule_for_edit);
                        cx.notify();
                    });
                },
            );

            let st_del = state.clone();
            let ipc_del = ipc.clone();
            let rule_id = rule.id.clone();
            let del_btn = rule_action_button(
                state,
                cx,
                palette,
                SharedString::from(format!("rule-delete-{idx}")),
                tr(loc, TextKey::CategoryRuleDelete).into(),
                base + 204 + idx as isize * 10,
                false,
                move |_, cx| {
                    let mut updated = None;
                    st_del.update(cx, |s, cx| {
                        if idx < s.settings.category_rules.len() {
                            s.settings.category_rules.remove(idx);
                        }
                        let editing_same = s
                            .rule_editor
                            .as_ref()
                            .and_then(|d| d.editing_id.as_deref())
                            == Some(rule_id.as_str());
                        if editing_same {
                            s.close_category_rule_editor();
                        }
                        updated = Some(s.settings.clone());
                        cx.notify();
                    });
                    if let Some(next) = updated {
                        ipc_del.send(DaemonCommand::UpdateSettings(next));
                    }
                },
            );

            let mut card = div()
                .w_full()
                .min_w_0()
                .rounded_xl()
                .bg(palette.surface)
                .border_1()
                .border_color(palette.border)
                .px_3()
                .py_2()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    div()
                                        .type_body_strong()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if rule.enabled {
                                            palette.text
                                        } else {
                                            palette.text_muted
                                        })
                                        .truncate()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_md()
                                        .bg(cat_tint)
                                        .type_caption()
                                        .text_color(cat_color)
                                        .child(app_icon(cat_icon, 11.0, cat_color))
                                        .child(crate::theme::category_label(loc, rule.category)),
                                )
                                .child(status_pill(
                                    if rule.enabled {
                                        tr(loc, TextKey::EnabledStatus)
                                    } else {
                                        tr(loc, TextKey::CategoryRuleDisabled)
                                    },
                                    rule.enabled,
                                    palette,
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1()
                                .child(toggle)
                                .child(up_btn)
                                .child(down_btn)
                                .child(edit_btn)
                                .child(del_btn),
                        ),
                );

            if !summary.is_empty() {
                card = card.child(
                    div()
                        .font_family(FONT_MONO)
                        .type_caption()
                        .text_color(palette.readable_secondary())
                        .whitespace_normal()
                        .child(summary),
                );
            }
            if let Some(folder) = &rule.folder {
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .type_caption()
                        .text_color(palette.readable_secondary())
                        .child(app_icon(AppIcon::Folder, 12.0, palette.text_muted))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(folder.to_string_lossy().to_string()),
                        ),
                );
                if !crate::state::path_within_root(folder, &settings.default_download_dir) {
                    card = card.child(
                        div()
                            .type_caption()
                            .text_color(palette.danger)
                            .whitespace_normal()
                            .child(tr(loc, TextKey::CategoryRuleFolderOutsideRoot)),
                    );
                }
            }
            content = content.child(card);
        }
    }

    if let Some(draft) = draft {
        content = content.child(
            div()
                .mt_3()
                .w_full()
                .child(render_category_rule_editor(
                    state,
                    &draft,
                    rule_inputs,
                    loc,
                    ipc,
                    palette,
                    cx,
                    base,
                )),
        );
    }

    content
}

#[allow(clippy::too_many_arguments)]
fn render_category_rule_editor(
    state: &Entity<AppState>,
    draft: &CategoryRuleDraft,
    rule_inputs: Option<CategoryRuleInputs<'_>>,
    loc: Locale,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
    base: isize,
) -> impl IntoElement {
    let is_edit = draft.editing_id.is_some();
    let default_root = state.read(cx).settings.default_download_dir.clone();
    let name_box = if let Some(name_input) = rule_inputs.and_then(|ri| ri.name) {
        crate::a11y::input_frame(
            cx,
            palette,
            name_input,
            div()
                .flex_1()
                .min_w_0()
                .h(px(30.))
                .px_2p5()
                .rounded_md()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border)
                .flex()
                .items_center(),
        )
        .child(Input::new(name_input).appearance(false))
        .into_any_element()
    } else {
        div()
            .flex_1()
            .type_body()
            .text_color(palette.readable_secondary())
            .child(draft.name.clone())
            .into_any_element()
    };

    let mut editor = card_box(palette)
        .py_2p5()
        .gap_2()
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
                        .child(if is_edit {
                            tr(loc, TextKey::CategoryRuleEdit)
                        } else {
                            tr(loc, TextKey::CategoryRuleAdd)
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .type_caption()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.readable_secondary())
                        .child(tr(loc, TextKey::CategoryRuleNameLabel)),
                )
                .child(div().flex().items_center().gap_2().child(name_box)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .type_caption()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.readable_secondary())
                        .child(tr(loc, TextKey::CategoryRulePatternsLabel)),
                ),
        );

    let pattern_inputs = rule_inputs.map(|ri| ri.patterns).unwrap_or(&[]);
    for (p_idx, pattern) in draft.patterns.iter().enumerate() {
        let mut field_pills = div().flex().items_center().gap_1();
        for (f_idx, field) in [
            CategoryPatternField::Url,
            CategoryPatternField::PageUrl,
            CategoryPatternField::Filename,
            CategoryPatternField::Extension,
        ]
        .into_iter()
        .enumerate()
        {
            let active = pattern.field == field;
            let st_field = state.clone();
            field_pills = field_pills.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if active {
                        palette.accent
                    } else {
                        palette.border
                    })
                    .bg(if active {
                        palette.accent_soft
                    } else {
                        palette.bg
                    })
                    .type_caption()
                    .whitespace_nowrap()
                    .text_color(if active {
                        palette.accent_text
                    } else {
                        palette.text_secondary
                    })
                    .a11y_dyn(
                        state,
                        cx,
                        palette,
                        SharedString::from(format!("rule-pat-field-{p_idx}-{f_idx}")),
                        rule_field_label(loc, field).into(),
                        base + 300 + p_idx as isize * 10 + f_idx as isize,
                        true,
                        move |_, cx| {
                            st_field.update(cx, |s, cx| {
                                if let Some(d) = s.rule_editor.as_mut()
                                    && let Some(p) = d.patterns.get_mut(p_idx)
                                {
                                    p.field = field;
                                }
                                cx.notify();
                            });
                        },
                    )
                    .child(rule_field_label(loc, field)),
            );
        }

        let pattern_box = if let Some(input) = pattern_inputs.get(p_idx) {
            crate::a11y::input_frame(
                cx,
                palette,
                input,
                div()
                    .flex_1()
                    .min_w(px(120.))
                    .h(px(28.))
                    .px_2()
                    .rounded_md()
                    .bg(palette.bg)
                    .border_1()
                    .border_color(if category_pattern_error(&pattern.pattern).is_some() {
                        palette.danger
                    } else {
                        palette.border
                    })
                    .flex()
                    .items_center(),
            )
            .child(Input::new(input).appearance(false))
            .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w(px(120.))
                .type_body()
                .text_color(palette.readable_secondary())
                .child(pattern.pattern.clone())
                .into_any_element()
        };

        let st_remove = state.clone();
        let remove_btn = rule_action_button(
            state,
            cx,
            palette,
            SharedString::from(format!("rule-pat-remove-{p_idx}")),
            tr(loc, TextKey::CategoryRuleRemovePattern).into(),
            base + 350 + p_idx as isize,
            false,
            move |_, cx| {
                st_remove.update(cx, |s, cx| {
                    s.remove_category_rule_pattern(p_idx);
                    cx.notify();
                });
            },
        );

        let mut row = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(field_pills)
                    .child(pattern_box)
                    .child(remove_btn),
            );
        if let Some(err_key) = category_pattern_error(&pattern.pattern) {
            row = row.child(
                div()
                    .type_caption()
                    .text_color(palette.danger)
                    .child(tr(loc, err_key)),
            );
        }
        editor = editor.child(row);
    }

    if draft.patterns.is_empty() {
        editor = editor.child(
            div()
                .type_caption()
                .text_color(palette.danger)
                .child(tr(loc, TextKey::CategoryRuleNoPatterns)),
        );
    }

    let st_add_pat = state.clone();
    let add_pattern_btn = rule_action_button(
        state,
        cx,
        palette,
        "rule-add-pattern-btn".into(),
        tr(loc, TextKey::CategoryRuleAddPattern).into(),
        base + 360,
        false,
        move |_, cx| {
            st_add_pat.update(cx, |s, cx| {
                s.add_category_rule_pattern();
                cx.notify();
            });
        },
    );
    editor = editor.child(div().flex().child(add_pattern_btn));

    // Any / All
    let mut mode_pills = div().flex().items_center().gap_1();
    for (m_idx, (all, label)) in [
        (false, tr(loc, TextKey::CategoryRuleMatchAny)),
        (true, tr(loc, TextKey::CategoryRuleMatchAll)),
    ]
    .into_iter()
    .enumerate()
    {
        let active = draft.match_all == all;
        let st_mode = state.clone();
        mode_pills = mode_pills.child(
            div()
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(if active {
                    palette.accent
                } else {
                    palette.border
                })
                .bg(if active {
                    palette.accent_soft
                } else {
                    palette.bg
                })
                .type_caption()
                .text_color(if active {
                    palette.accent_text
                } else {
                    palette.text_secondary
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("rule-mode-{m_idx}")),
                    label.into(),
                    base + 370 + m_idx as isize,
                    true,
                    move |_, cx| {
                        st_mode.update(cx, |s, cx| {
                            if let Some(d) = s.rule_editor.as_mut() {
                                d.match_all = all;
                            }
                            cx.notify();
                        });
                    },
                )
                .child(label),
        );
    }
    editor = editor.child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .type_caption()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.readable_secondary())
                    .child(tr(loc, TextKey::CategoryRuleMatchModeLabel)),
            )
            .child(mode_pills),
    );

    // Category
    let mut cat_pills = div().flex().flex_wrap().gap_1();
    for (c_idx, category) in DownloadCategory::ALL.iter().copied().enumerate() {
        let active = draft.category == category;
        let (icon, color, tint, _) = crate::theme::category_visual(category, palette);
        let st_cat = state.clone();
        let label = crate::theme::category_label(loc, category);
        cat_pills = cat_pills.child(
            div()
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(if active {
                    palette.accent
                } else {
                    palette.border
                })
                .bg(if active { tint } else { palette.bg })
                .flex()
                .items_center()
                .gap_1()
                .type_caption()
                .text_color(if active {
                    palette.text
                } else {
                    palette.text_secondary
                })
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("rule-cat-{c_idx}")),
                    label.into(),
                    base + 380 + c_idx as isize,
                    true,
                    move |_, cx| {
                        st_cat.update(cx, |s, cx| {
                            if let Some(d) = s.rule_editor.as_mut() {
                                d.category = category;
                            }
                            cx.notify();
                        });
                    },
                )
                .child(app_icon(icon, 11.0, color))
                .child(label),
        );
    }
    editor = editor.child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .type_caption()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.readable_secondary())
                    .child(tr(loc, TextKey::CategoryRuleCategoryLabel)),
            )
            .child(cat_pills),
    );

    // Folder picker
    let initial_folder = draft.folder.clone();
    let st_browse = state.clone();
    let browse_btn = rule_action_button(
        state,
        cx,
        palette,
        "rule-folder-browse".into(),
        tr(loc, TextKey::CaptureBrowse).into(),
        base + 390,
        false,
        move |window, cx| {
            let start = (!initial_folder.trim().is_empty()).then(|| initial_folder.clone());
            let loc = st_browse.read(cx).locale();
            let prompt = crate::platform::pick_folder(
                start,
                tr(loc, TextKey::ChooseFolderTitle).to_string(),
                Some(window),
            );
            let st_pick = st_browse.clone();
            window
                .spawn(cx, async move |cx| {
                    let Some(path) = prompt.await.ok().flatten() else {
                        return;
                    };
                    let value = path.to_string_lossy().to_string();
                    let _ = cx.update(|_, cx| {
                        st_pick.update(cx, |s, cx| {
                            if let Some(d) = s.rule_editor.as_mut() {
                                d.folder = value.clone();
                            }
                            cx.notify();
                        });
                    });
                })
                .detach();
        },
    );
    let folder_text = if draft.folder.trim().is_empty() {
        tr(loc, TextKey::CategoryRuleFolderNone).to_string()
    } else {
        draft.folder.clone()
    };
    let mut folder_row = div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px_2p5()
                .py_1()
                .rounded_md()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border)
                .type_caption()
                .text_color(if draft.folder.trim().is_empty() {
                    palette.text_muted
                } else {
                    palette.readable_secondary()
                })
                .truncate()
                .child(folder_text),
        )
        .child(browse_btn);
    if !draft.folder.trim().is_empty() {
        let st_clear = state.clone();
        folder_row = folder_row.child(rule_action_button(
            state,
            cx,
            palette,
            "rule-folder-clear".into(),
            tr(loc, TextKey::CategoryRuleClearFolder).into(),
            base + 391,
            false,
            move |_, cx| {
                st_clear.update(cx, |s, cx| {
                    if let Some(d) = s.rule_editor.as_mut() {
                        d.folder.clear();
                    }
                    cx.notify();
                });
            },
        ));
    }
    let folder_outside_root = !draft.folder.trim().is_empty()
        && !crate::state::path_within_root(Path::new(draft.folder.trim()), &default_root);
    let mut folder_section = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .type_caption()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.readable_secondary())
                .child(tr(loc, TextKey::CategoryRuleFolderLabel)),
        )
        .child(folder_row);
    if folder_outside_root {
        folder_section = folder_section.child(
            div()
                .type_caption()
                .text_color(palette.danger)
                .whitespace_normal()
                .child(tr(loc, TextKey::CategoryRuleFolderOutsideRoot)),
        );
    }
    editor = editor.child(folder_section);

    // Enabled toggle + actions
    let st_enabled = state.clone();
    let enabled_toggle = rule_toggle(
        state,
        cx,
        palette,
        "rule-editor-enabled".into(),
        tr(loc, TextKey::CategoryRuleEnabledLabel).into(),
        base + 392,
        draft.enabled,
        move |_, cx| {
            st_enabled.update(cx, |s, cx| {
                if let Some(d) = s.rule_editor.as_mut() {
                    d.enabled = !d.enabled;
                }
                cx.notify();
            });
        },
    );
    let st_cancel = state.clone();
    let cancel_btn = rule_action_button(
        state,
        cx,
        palette,
        "rule-editor-cancel".into(),
        tr(loc, TextKey::Cancel).into(),
        base + 393,
        false,
        move |_, cx| {
            st_cancel.update(cx, |s, cx| {
                s.close_category_rule_editor();
                cx.notify();
            });
        },
    );
    let st_save = state.clone();
    let ipc_save = ipc.clone();
    let save_btn = rule_action_button(
        state,
        cx,
        palette,
        "rule-editor-save".into(),
        tr(loc, TextKey::CategoryRuleSave).into(),
        base + 394,
        true,
        move |_, cx| {
            let mut updated = None;
            st_save.update(cx, |s, cx| {
                let Some(draft) = s.rule_editor.clone() else {
                    return;
                };
                if !category_rule_is_valid(&draft) {
                    return;
                }
                let folder = {
                    let raw = draft.folder.trim();
                    (!raw.is_empty()).then(|| PathBuf::from(raw))
                };
                let rule = CategoryRule {
                    id: draft
                        .editing_id
                        .clone()
                        .unwrap_or_else(generate_category_rule_id),
                    name: draft.name.trim().to_string(),
                    patterns: draft
                        .patterns
                        .iter()
                        .map(|p| CategoryPattern {
                            field: p.field,
                            pattern: p.pattern.trim().to_string(),
                        })
                        .collect(),
                    match_all: draft.match_all,
                    category: draft.category,
                    folder,
                    enabled: draft.enabled,
                };
                if let Some(id) = &draft.editing_id {
                    if let Some(existing) =
                        s.settings.category_rules.iter_mut().find(|r| &r.id == id)
                    {
                        *existing = rule;
                    } else {
                        s.settings.category_rules.push(rule);
                    }
                } else {
                    s.settings.category_rules.push(rule);
                }
                s.rule_editor = None;
                s.rule_editor_epoch = s.rule_editor_epoch.wrapping_add(1);
                updated = Some(s.settings.clone());
                cx.notify();
            });
            if let Some(next) = updated {
                ipc_save.send(DaemonCommand::UpdateSettings(next));
            }
        },
    );

    editor = editor.child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(enabled_toggle)
                    .child(
                        div()
                            .type_caption()
                            .text_color(palette.readable_secondary())
                            .child(tr(loc, TextKey::CategoryRuleEnabledLabel)),
                    ),
            )
            .child(div().flex().items_center().gap_2().child(cancel_btn).child(save_btn)),
    );

    editor
}

fn render_connection_tab(
    state: &Entity<AppState>,
    settings: &AppSettings,
    proxy_inputs: Option<ProxyInputs<'_>>,
    loc: Locale,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st_m = state.clone();
    let ipc_m = ipc.clone();
    let st_p = state.clone();
    let ipc_p = ipc.clone();

    let proxy_modes = [
        (ProxyMode::None, TextKey::ProxyNone),
        (ProxyMode::SystemWinHttp, TextKey::ProxySystem),
        (ProxyMode::PacScript, TextKey::ProxyPac),
        (ProxyMode::Custom, TextKey::ProxyCustom),
    ];
    let mut mode_pills = div().flex().flex_wrap().gap_1p5();
    for (mode_index, (mode, key)) in proxy_modes.into_iter().enumerate() {
        let active = settings.proxy.mode == mode;
        let st_pm = state.clone();
        let ipc_pm = ipc.clone();
        mode_pills = mode_pills.child(
            div()
                .px_2p5()
                .py_1()
                .rounded_md()
                .type_body()
                .bg(if active { palette.accent } else { palette.bg })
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
                    SharedString::from(format!("pmode-{mode:?}")),
                    tr(loc, key).into(),
                    Surface::SettingsDialog.base() + 300 + mode_index as isize,
                    true,
                    move |_, cx| {
                        // Keep Custom mode local until the user supplies a valid host:port and clicks Save,
                        // preventing an immediate daemon validation error toast on mode switch.
                        if mode == ProxyMode::Custom {
                            let has_host_port = {
                                let s = st_pm.read(cx);
                                s.settings
                                    .proxy
                                    .host
                                    .as_deref()
                                    .map(str::trim)
                                    .is_some_and(|h| !h.is_empty())
                                    && s.settings.proxy.port.is_some_and(|p| p > 0)
                            };
                            if !has_host_port {
                                st_pm.update(cx, |s, cx| {
                                    s.settings.proxy.mode = ProxyMode::Custom;
                                    cx.notify();
                                });
                                return;
                            }
                        }
                        apply_setting_update(&st_pm, &ipc_pm, cx, |s| {
                            s.proxy.mode = mode;
                        });
                    },
                )
                .child(tr(loc, key)),
        );
    }

    let custom_kinds = [
        (CustomProxyKind::Http, "HTTP"),
        (CustomProxyKind::Https, "HTTPS"),
        (CustomProxyKind::Socks5, "SOCKS5"),
    ];
    let mut kind_pills = div().flex().items_center().gap_1();
    for (kind_index, (kind, lbl)) in custom_kinds.into_iter().enumerate() {
        let active = settings.proxy.custom_kind == kind;
        let st_k = state.clone();
        let ipc_k = ipc.clone();
        kind_pills = kind_pills.child(
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .type_body()
                .bg(if active {
                    palette.accent_soft
                } else {
                    palette.bg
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
                    SharedString::from(format!("pkind-{lbl}")),
                    tr(loc, TextKey::ProxyKindA11y).replace("{}", lbl).into(),
                    Surface::SettingsDialog.base() + 320 + kind_index as isize,
                    true,
                    move |_, cx| {
                        let has_host_port = {
                            let s = st_k.read(cx);
                            s.settings
                                .proxy
                                .host
                                .as_deref()
                                .map(str::trim)
                                .is_some_and(|h| !h.is_empty())
                                && s.settings.proxy.port.is_some_and(|p| p > 0)
                        };
                        if !has_host_port {
                            st_k.update(cx, |s, cx| {
                                s.settings.proxy.custom_kind = kind;
                                cx.notify();
                            });
                            return;
                        }
                        apply_setting_update(&st_k, &ipc_k, cx, |s| {
                            s.proxy.custom_kind = kind;
                        });
                    },
                )
                .child(lbl),
        );
    }

    let proxy_detail = match settings.proxy.mode {
        ProxyMode::PacScript => proxy_inputs.as_ref().map(|pi| {
            let pac_inp = pi.pac_url.clone();
            let st_save = state.clone();
            let ipc_save = ipc.clone();
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    crate::a11y::input_frame(
                        cx,
                        palette,
                        pi.pac_url,
                        div()
                            .flex_1()
                            .h(px(30.))
                            .px_2p5()
                            .rounded_md()
                            .bg(palette.bg)
                            .border_1()
                            .border_color(palette.border)
                            .flex()
                            .items_center(),
                    )
                    .child(Input::new(pi.pac_url).appearance(false)),
                )
                .child(
                    div()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(palette.accent)
                        .type_body()
                        .text_color(palette.on_accent)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-save-pac",
                            true,
                            move |_, cx| {
                                let url = pac_inp.read(cx).value().trim().to_string();
                                apply_setting_update(&st_save, &ipc_save, cx, |s| {
                                    s.proxy.pac_url = (!url.is_empty()).then_some(url);
                                });
                            },
                        )
                        .child(tr(loc, TextKey::SavePacBtn)),
                )
                .into_any_element()
        }),
        ProxyMode::Custom => proxy_inputs.as_ref().map(|pi| {
            let hp_inp = pi.host_port.clone();
            let u_inp = pi.username.clone();
            let p_inp = pi.password.clone();
            let st_save = state.clone();
            let ipc_save = ipc.clone();
            div()
                .pt_2()
                .flex()
                .flex_col()
                .gap_2()
                .child(kind_pills)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            crate::a11y::input_frame(
                                cx,
                                palette,
                                pi.host_port,
                                div()
                                    .flex_1()
                                    .h(px(30.))
                                    .px_2p5()
                                    .rounded_md()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .items_center(),
                            )
                            .child(Input::new(pi.host_port).appearance(false)),
                        )
                        .child(
                            crate::a11y::input_frame(
                                cx,
                                palette,
                                pi.username,
                                div()
                                    .w(px(120.))
                                    .h(px(30.))
                                    .px_2p5()
                                    .rounded_md()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .items_center(),
                            )
                            .child(Input::new(pi.username).appearance(false)),
                        )
                        .child(
                            crate::a11y::input_frame(
                                cx,
                                palette,
                                pi.password,
                                div()
                                    .w(px(120.))
                                    .h(px(30.))
                                    .px_2p5()
                                    .rounded_md()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .items_center(),
                            )
                            .child(Input::new(pi.password).appearance(false)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .type_body()
                                .text_color(palette.readable_secondary())
                                .children(
                                    settings
                                        .proxy
                                        .has_password
                                        .then(|| app_icon(AppIcon::Check, 12.0, palette.ok)),
                                )
                                .child(if settings.proxy.has_password {
                                    tr(loc, TextKey::ProxyStoredNotice)
                                } else {
                                    tr(loc, TextKey::ProxyHostPortHint)
                                }),
                        )
                        .child(
                            div()
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(palette.accent)
                                .type_body()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.on_accent)
                                .a11y(
                                    state,
                                    cx,
                                    loc,
                                    palette,
                                    "btn-save-proxy",
                                    true,
                                    move |window, cx| {
                                        let hp = hp_inp.read(cx).value().trim().to_string();
                                        let (host, port) = if let Some((h, p)) = hp.rsplit_once(':')
                                        {
                                            let host_trimmed = h.trim().trim_matches(['[', ']']);
                                            let parsed_port =
                                                p.trim().parse::<u16>().ok().filter(|&v| v > 0);
                                            if !host_trimmed.is_empty() && parsed_port.is_some() {
                                                (Some(host_trimmed.to_string()), parsed_port)
                                            } else {
                                                (None, None)
                                            }
                                        } else {
                                            (None, None)
                                        };
                                        if host.is_none() || port.is_none() {
                                            st_save.update(cx, |s, cx| {
                                                let loc = s.locale();
                                                s.push_toast(
                                                    tr(loc, TextKey::InvalidProxyHostPortToast)
                                                        .into(),
                                                );
                                                cx.notify();
                                            });
                                            return;
                                        }
                                        let user = u_inp.read(cx).value().trim().to_string();
                                        let pass = p_inp.read(cx).value().to_string();
                                        apply_setting_update(&st_save, &ipc_save, cx, |s| {
                                            s.proxy.mode = ProxyMode::Custom;
                                            s.proxy.host = host;
                                            s.proxy.port = port;
                                            s.proxy.username =
                                                (!user.is_empty()).then_some(user.clone());
                                        });
                                        if !pass.is_empty() {
                                            ipc_save.send(DaemonCommand::SetProxyAuth {
                                                username: (!user.is_empty()).then_some(user),
                                                password: pass,
                                            });
                                            // Clear plaintext password from UI state immediately after sending to daemon DPAPI vault.
                                            p_inp.update(cx, |inp, cx| {
                                                inp.set_value(String::new(), window, cx);
                                            });
                                        }
                                    },
                                )
                                .child(tr(loc, TextKey::SaveProxyAuth)),
                        ),
                )
                .into_any_element()
        }),
        _ => None,
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabConnection),
            tr(loc, TextKey::ConnectionSubtitle),
            palette,
        ))
        .child(section_label(
            tr(loc, TextKey::MultiSegmentEngineSection),
            palette,
        ))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::DefaultConnectionsLabel),
                    Some(tr(loc, TextKey::DefaultConnectionsDesc)),
                    true,
                    palette,
                    prism_stepper(
                        state,
                        cx,
                        loc,
                        Surface::SettingsDialog,
                        "conn-default",
                        tr(loc, TextKey::DefaultConnectionsLabel),
                        settings.default_connections,
                        palette,
                        move |_, cx| {
                            apply_setting_update(&st_m, &ipc_m, cx, |s| {
                                s.default_connections =
                                    s.default_connections.saturating_sub(1).max(1);
                            });
                        },
                        move |_, cx| {
                            apply_setting_update(&st_p, &ipc_p, cx, |s| {
                                s.default_connections = (s.default_connections + 1).min(32);
                            });
                        },
                    ),
                ))
                .child(setting_row(
                    tr(loc, TextKey::StrictResumeLabel),
                    Some(tr(loc, TextKey::StrictResumeDesc)),
                    false,
                    palette,
                    status_pill(tr(loc, TextKey::StatusEnforced), true, palette),
                )),
        )
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::ProxySection), palette))
        .child(
            card_box(palette).child(
                div()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .type_body()
                            .text_color(palette.readable_secondary())
                            .child(tr(loc, TextKey::ProxyModeLabel)),
                    )
                    .child(mode_pills)
                    .children(proxy_detail),
            ),
        )
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::Aria2Section), palette))
        .child(render_aria2_card(
            state,
            settings,
            proxy_inputs.as_ref(),
            loc,
            ipc,
            palette,
            cx,
        ))
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::FingerprintSection), palette))
        .child(card_box(palette).child(setting_row(
            tr(loc, TextKey::DefaultBrowserProfileLabel),
            Some(tr(loc, TextKey::DefaultBrowserProfileDesc)),
            false,
            palette,
            {
                let mut pills = div().flex().flex_wrap().gap_1();
                for (profile_index, id) in SUPPORTED_CLIENT_PROFILES.iter().enumerate() {
                    let active = settings.default_client_profile == *id;
                    let st_p = state.clone();
                    let ipc_p = ipc.clone();
                    let id_owned = id.to_string();
                    pills = pills.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .type_body()
                            .bg(if active { palette.accent } else { palette.bg })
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
                                SharedString::from(format!("profile-{id}")),
                                tr(loc, TextKey::FingerprintPrefix)
                                    .replace("{}", id)
                                    .into(),
                                Surface::SettingsDialog.base() + 340 + profile_index as isize,
                                true,
                                move |_, cx| {
                                    apply_setting_update(&st_p, &ipc_p, cx, |s| {
                                        s.default_client_profile = id_owned.clone();
                                    });
                                },
                            )
                            .child(id.to_string()),
                    );
                }
                pills
            },
        )))
}

fn render_aria2_card(
    state: &Entity<AppState>,
    settings: &AppSettings,
    proxy_inputs: Option<&ProxyInputs<'_>>,
    loc: Locale,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st_toggle = state.clone();
    let ipc_toggle = ipc.clone();
    let port_input = proxy_inputs.and_then(|pi| pi.aria2_port.cloned());
    let token_input = proxy_inputs.and_then(|pi| pi.aria2_token.cloned());
    let status = state.read(cx).aria2_status.clone();
    let endpoint = status
        .as_ref()
        .filter(|s| s.listening)
        .map(|s| s.endpoint.clone())
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/jsonrpc", settings.aria2_rpc_port));
    let clear_armed = state.read(cx).aria2_clear_confirm;

    let mut port_row = div().flex().items_center().gap_2();
    if let Some(inp) = port_input {
        let st_save = state.clone();
        let ipc_save = ipc.clone();
        port_row = port_row
            .child(
                crate::a11y::input_frame(
                    cx,
                    palette,
                    &inp,
                    div()
                        .w(px(120.))
                        .h(px(30.))
                        .px_2p5()
                        .rounded_md()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .items_center(),
                )
                .child(Input::new(&inp).appearance(false)),
            )
            .child(
                div()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(palette.accent)
                    .type_body()
                    .text_color(palette.on_accent)
                    .a11y(
                        state,
                        cx,
                        loc,
                        palette,
                        "btn-save-aria2-port",
                        true,
                        move |_, cx| {
                            let raw = inp.read(cx).value().trim().to_string();
                            let port = raw.parse::<u16>().ok().filter(|p| *p > 0);
                            let Some(port) = port else {
                                st_save.update(cx, |s, cx| {
                                    let loc2 = s.locale();
                                    s.push_toast(tr(loc2, TextKey::Aria2InvalidPortToast).into());
                                    cx.notify();
                                });
                                return;
                            };
                            apply_setting_update(&st_save, &ipc_save, cx, |s| {
                                s.aria2_rpc_port = port;
                            });
                            ipc_save.send(DaemonCommand::GetAria2Status);
                        },
                    )
                    .child(tr(loc, TextKey::Aria2SaveBtn)),
            );
    }

    let mut token_row = div().flex().items_center().gap_2();
    if let Some(inp) = token_input {
        let st_save = state.clone();
        let ipc_save = ipc.clone();
        token_row = token_row
            .child(
                crate::a11y::input_frame(
                    cx,
                    palette,
                    &inp,
                    div()
                        .flex_1()
                        .min_w(px(160.))
                        .h(px(30.))
                        .px_2p5()
                        .rounded_md()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .items_center(),
                )
                .child(Input::new(&inp).appearance(false)),
            )
            .child(
                div()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(palette.accent)
                    .type_body()
                    .text_color(palette.on_accent)
                    .a11y(
                        state,
                        cx,
                        loc,
                        palette,
                        "btn-save-aria2-token",
                        true,
                        move |window, cx| {
                            let token = inp.read(cx).value().trim().to_string();
                            // Empty input keeps the stored token; clearing is an explicit action below.
                            if !token.is_empty() {
                                ipc_save.send(DaemonCommand::SetAria2RpcToken {
                                    token,
                                    clear: false,
                                });
                            }
                            inp.update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
                            st_save.update(cx, |_, cx| {
                                ipc_save.send(DaemonCommand::GetAria2Status);
                                cx.notify();
                            });
                        },
                    )
                    .child(tr(loc, TextKey::Aria2SaveBtn)),
            );
    }

    let st_clear = state.clone();
    let ipc_clear = ipc.clone();
    let clear_btn = div()
        .px_2p5()
        .py_1()
        .rounded_md()
        .type_body()
        .bg(if clear_armed {
            palette.danger
        } else {
            palette.bg
        })
        .border_1()
        .border_color(palette.border)
        .text_color(if clear_armed {
            palette.on_accent
        } else {
            palette.text_secondary
        })
        .a11y(
            state,
            cx,
            loc,
            palette,
            "btn-clear-aria2-token",
            true,
            move |_, cx| {
                st_clear.update(cx, |s, cx| {
                    if s.aria2_clear_confirm {
                        ipc_clear.send(DaemonCommand::SetAria2RpcToken {
                            token: String::new(),
                            clear: true,
                        });
                        ipc_clear.send(DaemonCommand::GetAria2Status);
                        s.aria2_clear_confirm = false;
                    } else {
                        s.aria2_clear_confirm = true;
                    }
                    cx.notify();
                });
            },
        )
        .child(if clear_armed {
            tr(loc, TextKey::Aria2ClearConfirm)
        } else {
            tr(loc, TextKey::Aria2ClearToken)
        });

    let token_copy = status.as_ref().and_then(|s| s.token.clone());
    let endpoint_copy = endpoint.clone();
    let st_copy = state.clone();
    let st_copy_token = state.clone();
    let token_for_copy = token_copy.clone();

    card_box(palette)
        .child(setting_row(
            tr(loc, TextKey::Aria2EnabledLabel),
            Some(tr(loc, TextKey::Aria2EnabledDesc)),
            true,
            palette,
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(status_pill(
                    if status.as_ref().is_some_and(|s| s.listening) {
                        tr(loc, TextKey::Aria2Listening)
                    } else {
                        tr(loc, TextKey::Aria2NotListening)
                    },
                    status.as_ref().is_some_and(|s| s.listening),
                    palette,
                ))
                .child(prism_toggle(
                    state,
                    cx,
                    "aria2-enabled",
                    settings.aria2_rpc_enabled,
                    palette,
                    move |_, cx| {
                        apply_setting_update(&st_toggle, &ipc_toggle, cx, |s| {
                            s.aria2_rpc_enabled = !s.aria2_rpc_enabled;
                        });
                        ipc_toggle.send(DaemonCommand::GetAria2Status);
                    },
                )),
        ))
        .child(setting_row(
            tr(loc, TextKey::Aria2PortLabel),
            Some(tr(loc, TextKey::Aria2PortDesc)),
            true,
            palette,
            port_row,
        ))
        .child(setting_row(
            tr(loc, TextKey::Aria2TokenLabel),
            Some(tr(loc, TextKey::Aria2TokenRequired)),
            true,
            palette,
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(status_pill(
                    if status.as_ref().is_some_and(|s| s.token_configured) {
                        tr(loc, TextKey::Aria2TokenStored)
                    } else {
                        tr(loc, TextKey::Aria2TokenMissing)
                    },
                    status.as_ref().is_some_and(|s| s.token_configured),
                    palette,
                ))
                .child(token_row)
                .child(clear_btn),
        ))
        .children(status.as_ref().and_then(|s| s.error.clone()).map(|err| {
            div()
                .px_2()
                .py_1p5()
                .type_body()
                .text_color(palette.danger)
                .child(err)
        }))
        .child(
            div()
                .px_2()
                .py_2()
                .type_body()
                .text_color(palette.readable_secondary())
                .child(tr(loc, TextKey::Aria2PurgeNote)),
        )
        .child(setting_row(
            tr(loc, TextKey::Aria2EndpointLabel),
            Some(tr(loc, TextKey::Aria2EndpointDesc)),
            false,
            palette,
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(endpoint.clone()),
                )
                .child(
                    div()
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .type_body()
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-copy-aria2-endpoint",
                            true,
                            move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    endpoint_copy.clone(),
                                ));
                                st_copy.update(cx, |s, cx| {
                                    let loc2 = s.locale();
                                    s.push_success_toast(
                                        tr(loc2, TextKey::Aria2CopiedToast).to_string(),
                                    );
                                    cx.notify();
                                });
                            },
                        )
                        .child(tr(loc, TextKey::Aria2CopyEndpoint)),
                )
                .children(token_for_copy.map(|tok| {
                    div()
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .type_body()
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-copy-aria2-token",
                            true,
                            move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(tok.clone()));
                                st_copy_token.update(cx, |s, cx| {
                                    let loc2 = s.locale();
                                    s.push_success_toast(
                                        tr(loc2, TextKey::Aria2CopiedToast).to_string(),
                                    );
                                    cx.notify();
                                });
                            },
                        )
                        .child(tr(loc, TextKey::Aria2CopyToken))
                })),
        ))
}

fn render_speed_tab(
    state: &Entity<AppState>,
    settings: &AppSettings,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st_m = state.clone();
    let ipc_m = ipc.clone();
    let st_p = state.clone();
    let ipc_p = ipc.clone();
    let loc = state.read(cx).locale();

    let presets: &[(&str, Option<u64>)] = &[
        ("Unlimited", None),
        ("1 MB/s", Some(1024 * 1024)),
        ("5 MB/s", Some(5 * 1024 * 1024)),
        ("10 MB/s", Some(10 * 1024 * 1024)),
        ("25 MB/s", Some(25 * 1024 * 1024)),
        ("50 MB/s", Some(50 * 1024 * 1024)),
    ];

    let mut preset_row = div().flex().flex_wrap().gap_1p5();
    for (preset_index, &(label, limit_opt)) in presets.iter().enumerate() {
        let active = settings.global_speed_limit_bps == limit_opt;
        let st_next = state.clone();
        let ipc_next = ipc.clone();
        preset_row = preset_row.child(
            div()
                .px_2p5()
                .py_1()
                .rounded_md()
                .type_body()
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .bg(if active { palette.accent } else { palette.bg })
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
                    SharedString::from(format!("spd-{label}")),
                    tr(loc, TextKey::SpeedLimitA11y)
                        .replace("{}", &if label == "Unlimited" {
                            tr(loc, TextKey::SpeedLimitUnlimited).to_string()
                        } else {
                            label.to_string()
                        })
                        .into(),
                    Surface::SettingsDialog.base() + 400 + preset_index as isize,
                    true,
                    move |_, cx| {
                        apply_setting_update(&st_next, &ipc_next, cx, |s| {
                            s.global_speed_limit_bps = limit_opt;
                        });
                    },
                )
                .child(if label == "Unlimited" {
                    tr(loc, TextKey::SpeedLimitUnlimited)
                } else {
                    label
                }),
        );
    }

    let current_limit_desc = settings
        .global_speed_limit_bps
        .map(|b| {
            tr(loc, TextKey::ActiveCapPrefix).replace("{}", &format_speed(b))
        })
        .unwrap_or_else(|| tr(loc, TextKey::ActiveCapUnlimited).to_string());

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabSpeedAndQueues),
            tr(loc, TextKey::SpeedQueuesSubtitle),
            palette,
        ))
        .child(section_label(tr(loc, TextKey::ConcurrencySection), palette))
        .child(card_box(palette).child(setting_row(
            tr(loc, TextKey::MaxConcurrentLabel),
            Some(tr(loc, TextKey::MaxConcurrentDesc)),
            false,
            palette,
            prism_stepper(
                state,
                cx,
                loc,
                Surface::SettingsDialog,
                "spd-conc",
                tr(loc, TextKey::MaxConcurrentLabel),
                settings.max_concurrent_downloads,
                palette,
                move |_, cx| {
                    apply_setting_update(&st_m, &ipc_m, cx, |s| {
                        s.max_concurrent_downloads =
                            s.max_concurrent_downloads.saturating_sub(1).max(1);
                    });
                },
                move |_, cx| {
                    apply_setting_update(&st_p, &ipc_p, cx, |s| {
                        s.max_concurrent_downloads = (s.max_concurrent_downloads + 1).min(16);
                    });
                },
            ),
        )))
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::GlobalBandwidthSection), palette))
        .child(
            card_box(palette).child(
                div()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .type_body_strong()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text)
                                    .child(tr(loc, TextKey::TokenBucketDesc)),
                            )
                            .child(
                                div()
                                    .type_body()
                                    .text_color(palette.accent_text)
                                    .child(current_limit_desc),
                            ),
                    )
                    .child(preset_row),
            ),
        )
}

fn render_browser_tab(
    state: &Entity<AppState>,
    ipc: &IpcClient,
    bridge: Option<&BridgeInfo>,
    connected: bool,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let loc = state.read(cx).locale();
    let updating_ext = state.read(cx).updating_extension;
    let token_copy = bridge.map(|b| b.token.clone()).unwrap_or_default();
    let port_text = bridge
        .map(|b| b.port.to_string())
        .unwrap_or_else(|| "41920".to_string());
    let token_preview = if token_copy.chars().count() >= 12 {
        format!(
            "{}••••{}",
            truncate_chars(&token_copy, 6),
            tail_chars(&token_copy, 4)
        )
    } else {
        tr(loc, TextKey::WaitingForDaemon).to_string()
    };

    let st_toast = state.clone();
    let browsers = detect_installed_browsers();
    let chrome_ext_dir = resolve_extension_dir(false);
    let firefox_ext_dir = resolve_extension_dir(true);
    let ext_version = read_extension_version(chrome_ext_dir.as_ref().or(firefox_ext_dir.as_ref()))
        .unwrap_or_else(|| tr(loc, TextKey::NotBuiltWord).to_string());
    let ext_build_desc = tr(loc, TextKey::ExtensionBuildDesc).replace("{}", &ext_version);
    let chrome_ext_label = chrome_ext_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| tr(loc, TextKey::NotBuiltHint).to_string());
    let firefox_ext_label = firefox_ext_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| tr(loc, TextKey::NotBuiltHint).to_string());

    let mut browser_card = card_box(palette);
    for (idx, browser) in browsers.iter().enumerate() {
        let divider = idx + 1 < browsers.len();
        let installed = browser.exe_path.is_some();
        let ext_dir = if browser.is_firefox {
            firefox_ext_dir.clone()
        } else {
            chrome_ext_dir.clone()
        };
        let sub = if installed {
            if browser.is_firefox {
                tr(loc, TextKey::BrowserFirefoxHint)
            } else {
                tr(loc, TextKey::BrowserChromeHint)
            }
        } else {
            tr(loc, TextKey::BrowserNotInstalled)
        };
        let exe_opt = browser.exe_path.clone();
        let ext_url = browser.extensions_url;
        let browser_name = browser.name;
        let is_firefox = browser.is_firefox;
        let st_install = state.clone();

        browser_card = browser_card.child(
            div()
                .w_full()
                .py_2p5()
                .border_b_1()
                .border_color(if divider {
                    palette.border_subtle
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            app_icon(
                                AppIcon::Globe,
                                15.0,
                                if installed {
                                    palette.text_secondary
                                } else {
                                    palette.text_muted
                                },
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .type_body_strong()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.text)
                                        .truncate()
                                        .child(browser_name),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .type_body()
                                        .text_color(palette.readable_secondary())
                                        .truncate()
                                        .child(sub),
                                ),
                        ),
                )
                .child(if installed {
                    div()
                        .flex_shrink_0()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(palette.surface_elevated)
                        .border_1()
                        .border_color(palette.border)
                        .hover(move |s| s.bg(palette.surface_hover))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .type_body()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text)
                        .a11y_dyn(
                            state,
                            cx,
                            palette,
                            SharedString::from(format!("install-browser-{idx}")),
                            tr(loc, TextKey::ExtensionInstallA11y)
                                .replace("{}", browser_name)
                                .into(),
                            Surface::SettingsDialog.base() + 500 + idx as isize,
                            true,
                            move |_, cx| {
                            if let Some(exe) = &exe_opt {
                                let _ = Command::new(exe).arg(ext_url).spawn();
                            }
                            if let Some(dir) = &ext_dir {
                                let _ = Command::new("explorer").arg(dir).spawn();
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    dir.display().to_string(),
                                ));
                                let msg = if is_firefox {
                                    tr(loc, TextKey::ExtensionInstallFirefoxHint)
                                        .replace("{}", browser_name)
                                } else {
                                    tr(loc, TextKey::ExtensionInstallChromeHint)
                                        .replace("{}", browser_name)
                                };
                                st_install.update(cx, |s, cx| {
                                    s.push_toast(msg);
                                    cx.notify();
                                });
                            } else {
                                st_install.update(cx, |s, cx| {
                                    s.push_toast(
                                        tr(loc, TextKey::ExtensionFilesMissingToast).to_string(),
                                    );
                                    cx.notify();
                                });
                            }
                        })
                        .child(
                            app_icon(AppIcon::ExternalLink, 12.0, palette.accent),
                        )
                        .child(tr(loc, TextKey::InstallBtn))
                            .into_any_element()
                } else {
                    div().into_any_element()
                }),
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabBrowserIntegration),
            tr(loc, TextKey::BrowserIntegrationSubtitle),
            palette,
        ))
        // Prism-style status callout banner with primary action CTA
        .child(
            div()
                .w_full()
                .mb_4()
                .px_4()
                .py_3()
                .rounded_xl()
                .bg(if connected {
                    palette.ok_soft
                } else {
                    palette.warn.opacity(0.16)
                })
                .border_1()
                .border_color(if connected {
                    palette.ok.opacity(0.35)
                } else {
                    palette.warn.opacity(0.35)
                })
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            app_icon(
                                if connected {
                                    AppIcon::CircleCheck
                                } else {
                                    AppIcon::TriangleAlert
                                },
                                ICON_MD,
                                if connected { palette.ok_text } else { palette.warn_text },
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .type_body()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(palette.text)
                                        .child(if connected {
                                            tr(loc, TextKey::BridgeListeningPrefix)
                                                .replace("{}", &port_text)
                                        } else {
                                            tr(loc, TextKey::DaemonBridgeOffline).to_string()
                                        }),
                                )
                                .child(
                                    div()
                                        .type_body()
                                        .text_color(palette.readable_secondary())
                                        .child(
                                            tr(loc, TextKey::TokenPreviewPrefix)
                                                .replace("{}", &token_preview),
                                        ),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px_3p5()
                        .py_1p5()
                        .rounded_lg()
                        .bg(palette.accent)
                        .hover(move |s| s.bg(palette.accent_hover))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .type_body()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.on_accent)
                        .a11y(state, cx, state.read(cx).locale(), palette, "copy-pairing-token", true, move |_, cx| {
                            if token_copy.is_empty() {
                                st_toast.update(cx, |s, cx| {
                                    s.push_toast(
                                        tr(loc, TextKey::PairingTokenUnavailableToast).to_string(),
                                    );
                                    cx.notify();
                                });
                            } else {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    token_copy.clone(),
                                ));
                                st_toast.update(cx, |s, cx| {
                                    s.push_success_toast(
                                        tr(loc, TextKey::PairingTokenCopiedToast).to_string(),
                                    );
                                    cx.notify();
                                });
                            }
                        })
                        .child(app_icon(AppIcon::Copy, 13.0, palette.on_accent))
                        .child(tr(loc, TextKey::CopyTokenBtn)),
                ),
        )
        .child(section_label(tr(loc, TextKey::BrowsersSection), palette))
        .child(browser_card)
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::ExtensionUpdatesSection), palette))
        .child(card_box(palette).child(setting_row(
            tr(loc, TextKey::ExtensionName),
            Some(ext_build_desc.as_str()),
            false,
            palette,
            {
                let st_upd = state.clone();
                let ext_src = resolve_extension_source_dir();
                let fallback_dir = chrome_ext_dir.clone().or_else(|| firefox_ext_dir.clone());
                div()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(if updating_ext {
                        palette.surface_elevated
                    } else {
                        palette.accent
                    })
                    .hover(move |s| {
                        s.bg(if updating_ext {
                            palette.surface_elevated
                        } else {
                            palette.accent_hover
                        })
                    })
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .type_body()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if updating_ext {
                        palette.readable_secondary()
                    } else {
                        palette.on_accent
                    })
                    .a11y(
                        state,
                        cx,
                        state.read(cx).locale(),
                        palette,
                        "btn-update-extension",
                        !updating_ext,
                        move |_, cx| {
                        if st_upd.read(cx).updating_extension {
                            return;
                        }
                        if let Some(src_dir) = ext_src.clone() {
                            st_upd.update(cx, |s, cx| {
                                s.updating_extension = true;
                                s.push_toast(
                                    tr(loc, TextKey::ExtensionUpdatingToast).to_string(),
                                );
                                cx.notify();
                            });
                            let st_done = st_upd.clone();
                            cx.spawn(async move |cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move {
                                        Command::new("cmd")
                                            .args(["/C", "npm", "run", "build"])
                                            .current_dir(&src_dir)
                                            .creation_flags(CREATE_NO_WINDOW)
                                            .output()
                                    })
                                    .await;
                                let msg = match res {
                                    Ok(out) if out.status.success() => {
                                        tr(loc, TextKey::ExtensionUpdatedToast).to_string()
                                    }
                                    Ok(out) => {
                                        let err = String::from_utf8_lossy(&out.stderr);
                                        format!(
                                            "{}{}",
                                            tr(loc, TextKey::ExtensionUpdateFailedPrefix),
                                            err.trim()
                                        )
                                    }
                                    Err(e) => format!(
                                        "{}{e}",
                                        tr(loc, TextKey::ExtensionUpdateFailedPrefix)
                                    ),
                                };
                                let _ = cx.update(|cx| {
                                    st_done.update(cx, |s, cx| {
                                        s.updating_extension = false;
                                        s.push_toast(msg);
                                        cx.notify();
                                    });
                                });
                            })
                            .detach();
                        } else if let Some(dir) = &fallback_dir {
                            let _ = Command::new("explorer").arg(dir).spawn();
                            st_upd.update(cx, |s, cx| {
                                s.push_toast(
                                    tr(loc, TextKey::ExtensionFolderReloadToast).to_string(),
                                );
                                cx.notify();
                            });
                        } else {
                            st_upd.update(cx, |s, cx| {
                                s.push_toast(
                                    tr(loc, TextKey::ExtensionDirNotFoundToast).to_string(),
                                );
                                cx.notify();
                            });
                        }
                    })
                    .child(
                        app_icon(
                            AppIcon::Redo,
                            12.0,
                            if updating_ext {
                                palette.text_muted
                            } else {
                                palette.on_accent
                            },
                        ),
                    )
                    .child(if updating_ext {
                        tr(loc, TextKey::UpdatingEllipsis)
                    } else {
                        tr(loc, TextKey::UpdateExtensionBtn)
                    })
            },
        )))
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::PinnedExtSection), palette))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::ChromiumIdLabel),
                    Some(chrome_ext_label.as_str()),
                    true,
                    palette,
                    {
                        let open_chrome = chrome_ext_dir.clone();
                        let st_open = state.clone();
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .max_w(px(160.))
                                    .truncate()
                                    .font_family(FONT_MONO)
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .child(CHROME_EXTENSION_ID),
                            )
                            .child(
                                div()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(palette.surface_elevated)
                                    .border_1()
                                    .border_color(palette.border)
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .type_body()
                                    .text_color(palette.text)
                                    .a11y(state, cx, state.read(cx).locale(), palette, "open-chrome-ext-dir", true, move |_, cx| {
                                        if let Some(dir) = &open_chrome {
                                            let _ = Command::new("explorer").arg(dir).spawn();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                dir.display().to_string(),
                                            ));
                                            st_open.update(cx, |s, cx| {
                                                s.push_toast(
                                                    tr(loc, TextKey::ChromeExtensionFolderOpenedToast)
                                                        .to_string(),
                                                );
                                                cx.notify();
                                            });
                                        }
                                    })
                                    .child(tr(loc, TextKey::OpenFolderBtn)),
                            )
                    },
                ))
                .child(setting_row(
                    tr(loc, TextKey::FirefoxIdLabel),
                    Some(firefox_ext_label.as_str()),
                    true,
                    palette,
                    {
                        let open_ff = firefox_ext_dir.clone();
                        let st_open = state.clone();
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .type_body()
                                    .text_color(palette.readable_secondary())
                                    .child(FIREFOX_EXTENSION_ID),
                            )
                            .child(
                                div()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(palette.surface_elevated)
                                    .border_1()
                                    .border_color(palette.border)
                                    .hover(move |s| s.bg(palette.surface_hover))
                                    .type_body()
                                    .text_color(palette.text)
                                    .a11y(state, cx, state.read(cx).locale(), palette, "open-firefox-ext-dir", true, move |_, cx| {
                                        if let Some(dir) = &open_ff {
                                            let _ = Command::new("explorer").arg(dir).spawn();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                dir.display().to_string(),
                                            ));
                                            st_open.update(cx, |s, cx| {
                                                s.push_toast(
                                                    tr(loc, TextKey::FirefoxExtensionFolderOpenedToast)
                                                        .to_string(),
                                                );
                                                cx.notify();
                                            });
                                        }
                                    })
                                    .child(tr(loc, TextKey::OpenFolderBtn)),
                            )
                    },
                ))
                .child(setting_row(
                    tr(loc, TextKey::NativeHostLabel),
                    Some(tr(loc, TextKey::NativeHostDesc)),
                    false,
                    palette,
                    {
                        let ipc_repair = ipc.clone();
                        let st_repair = state.clone();
                        div()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(palette.surface_elevated)
                            .border_1()
                            .border_color(palette.border)
                            .hover(move |s| s.bg(palette.surface_hover))
                            .type_body()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text)
                            .a11y(state, cx, state.read(cx).locale(), palette, "btn-repair-nmh", true, move |_, cx| {
                                st_repair.update(cx, |s, cx| {
                                    s.push_toast(
                                        tr(loc, TextKey::NmhRepairingToast).to_string(),
                                    );
                                    cx.notify();
                                });
                                ipc_repair.send(DaemonCommand::RepairNativeMessaging);
                            })
                            .child(tr(loc, TextKey::RepairNmhBtn))
                    },
                )),
        )
}

fn render_video_tab(
    state: &Entity<AppState>,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st = state.read(cx);
    let loc = st.locale();
    let installing = st.installing_tool;
    let tools_status: MediaToolsStatus = st
        .media_tools
        .clone()
        .unwrap_or_else(inspect_local_media_tools_fallback);

    let open_dir = tools_status.tools_dir.clone();
    let checksums_exists = tools_status.tools_dir.join("checksums.json").is_file();
    let ipc_refresh = ipc.clone();
    let st_refresh = state.clone();

    let render_tool_controls = |tool: MediaToolKind, info: &MediaToolInfo| {
        let is_busy = installing == Some(tool);
        let any_busy = installing.is_some();
        let (pill_label, pill_ok) = match info.source {
            MediaToolSource::Managed => (tr(loc, TextKey::ToolInstalledApp), true),
            MediaToolSource::SystemPath => (tr(loc, TextKey::ToolFoundSystem), true),
            MediaToolSource::Missing => (tr(loc, TextKey::ToolMissingStatus), false),
        };
        let btn_label = if is_busy {
            tr(loc, TextKey::DownloadingEllipsis)
        } else {
            match info.source {
                MediaToolSource::Managed => tr(loc, TextKey::ToolActionUpdate),
                MediaToolSource::SystemPath => tr(loc, TextKey::ToolActionDownloadToApp),
                MediaToolSource::Missing => tr(loc, TextKey::ToolActionDownload),
            }
        };
        let btn_id = match tool {
            MediaToolKind::YtDlp => "btn-install-ytdlp",
            MediaToolKind::Ffmpeg => "btn-install-ffmpeg",
            MediaToolKind::Deno => "btn-install-deno",
        };
        let st_click = state.clone();
        let ipc_click = ipc.clone();
        let is_primary = info.source == MediaToolSource::Missing && !any_busy;

        div()
            .flex()
            .items_center()
            .gap_2()
            .child(status_pill(pill_label, pill_ok, palette))
            .child(
                div()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(if is_primary {
                        palette.accent
                    } else {
                        palette.surface_elevated
                    })
                    .border_1()
                    .border_color(if is_primary {
                        palette.accent_hover
                    } else {
                        palette.border
                    })
                    .hover(move |s| {
                        s.bg(if any_busy {
                            palette.surface_elevated
                        } else if is_primary {
                            palette.accent_hover
                        } else {
                            palette.surface_hover
                        })
                    })
                    .type_body()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if any_busy {
                        palette.readable_secondary()
                    } else if is_primary {
                        palette.on_accent
                    } else {
                        palette.text
                    })
                    .a11y_dyn(
                        state,
                        cx,
                        palette,
                        SharedString::from(btn_id),
                        format!(
                            "{btn_label} {}",
                            match tool {
                                MediaToolKind::YtDlp => "yt-dlp",
                                MediaToolKind::Ffmpeg => "ffmpeg",
                                MediaToolKind::Deno => "deno",
                            }
                        )
                        .into(),
                        Surface::SettingsDialog.base() + 600,
                        !any_busy,
                        move |_, cx| {
                            if st_click.read(cx).installing_tool.is_some() {
                                return;
                            }
                            let name = match tool {
                                MediaToolKind::YtDlp => "yt-dlp.exe",
                                MediaToolKind::Ffmpeg => "ffmpeg.exe",
                                MediaToolKind::Deno => "deno.exe",
                            };
                            st_click.update(cx, |s, cx| {
                                s.installing_tool = Some(tool);
                                s.push_toast(format!(
                                    "{}",
                                    tr(loc, TextKey::ToolDownloadingPrefix).replace("{}", name)
                                ));
                                cx.notify();
                            });
                            ipc_click.send(DaemonCommand::InstallMediaTool { tool });
                        },
                    )
                    .child(btn_label),
            )
    };

    let ytdlp_sub = tools_status
        .ytdlp
        .path
        .clone()
        .unwrap_or_else(|| tr(loc, TextKey::ToolPathMissing).to_string());
    let ffmpeg_sub = tools_status
        .ffmpeg
        .path
        .clone()
        .unwrap_or_else(|| tr(loc, TextKey::ToolPathMissing).to_string());
    let deno_sub = tools_status
        .deno
        .path
        .clone()
        .unwrap_or_else(|| tr(loc, TextKey::ToolPathMissing).to_string());

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabVideoAndStreams),
            tr(loc, TextKey::VideoStreamsSubtitle),
            palette,
        ))
        .child(section_label(
            tr(loc, TextKey::MediaEnginesSection),
            palette,
        ))
        .child(
            card_box(palette)
                .child(setting_row(
                    "yt-dlp.exe",
                    Some(ytdlp_sub.as_str()),
                    true,
                    palette,
                    render_tool_controls(MediaToolKind::YtDlp, &tools_status.ytdlp),
                ))
                .child(setting_row(
                    "ffmpeg.exe",
                    Some(ffmpeg_sub.as_str()),
                    true,
                    palette,
                    render_tool_controls(MediaToolKind::Ffmpeg, &tools_status.ffmpeg),
                ))
                .child(setting_row(
                    "deno.exe",
                    Some(deno_sub.as_str()),
                    true,
                    palette,
                    render_tool_controls(MediaToolKind::Deno, &tools_status.deno),
                ))
                .child(setting_row(
                    tr(loc, TextKey::ManagedToolsFolderLabel),
                    Some(tr(loc, TextKey::ManagedToolsFolderDesc)),
                    false,
                    palette,
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(status_pill(
                            if checksums_exists {
                                tr(loc, TextKey::ChecksumVerified)
                            } else {
                                tr(loc, TextKey::ChecksumSystemEmpty)
                            },
                            checksums_exists,
                            palette,
                        ))
                        .child(
                            div()
                                .px_2p5()
                                .py_1()
                                .rounded_md()
                                .bg(palette.surface_elevated)
                                .border_1()
                                .border_color(palette.border)
                                .hover(move |s| s.bg(palette.surface_hover))
                                .type_body()
                                .text_color(palette.text)
                                .a11y(state, cx, state.read(cx).locale(), palette, "refresh-media-tools", true, move |_, cx| {
                                    ipc_refresh.send(DaemonCommand::GetMediaToolsStatus);
                                    st_refresh.update(cx, |s, cx| {
                                        s.push_success_toast(
                                            tr(loc, TextKey::ToolsRecheckedToast).to_string(),
                                        );
                                        cx.notify();
                                    });
                                })
                                .child(tr(loc, TextKey::CheckAgainBtn)),
                        )
                        .child(
                            div()
                                .px_2p5()
                                .py_1()
                                .rounded_md()
                                .bg(palette.surface_elevated)
                                .border_1()
                                .border_color(palette.border)
                                .hover(move |s| s.bg(palette.surface_hover))
                                .type_body()
                                .text_color(palette.text)
                                .a11y(state, cx, state.read(cx).locale(), palette, "open-tools-dir", true, move |_, _| {
                                    let _ = std::fs::create_dir_all(&open_dir);
                                    let _ = Command::new("explorer").arg(&open_dir).spawn();
                                })
                                .child(tr(loc, TextKey::OpenFolderBtn)),
                        ),
                )),
        )
}

fn build_mcp_config_snippet() -> String {
    let cli_path = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("magicdown-cli.exe")))
        .filter(|p| p.is_file())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "magicdown-cli.exe".to_string());
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "magicdown": {
                "command": cli_path,
                "args": ["mcp"]
            }
        }
    }))
    .unwrap_or_default()
}

fn render_security_tab(
    state: &Entity<AppState>,
    settings: &AppSettings,
    loc: Locale,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st1 = state.clone();
    let ipc1 = ipc.clone();
    let st_mcp = state.clone();
    let ipc_mcp = ipc.clone();
    let st_copy = state.clone();
    let mcp_snippet = build_mcp_config_snippet();
    let mcp_snippet_copy = mcp_snippet.clone();

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabSecurity),
            tr(loc, TextKey::SecuritySubtitle),
            palette,
        ))
        .child(section_label(
            tr(loc, TextKey::NetworkPolicySection),
            palette,
        ))
        .child(card_box(palette).child(setting_row(
            tr(loc, TextKey::AllowLocalNetLabel),
            Some(tr(loc, TextKey::AllowLocalNetDesc)),
            false,
            palette,
            prism_toggle(
                state,
                cx,
                "sec-local-net",
                settings.allow_local_network_downloads,
                palette,
                move |_, cx| {
                    apply_setting_update(&st1, &ipc1, cx, |s| {
                        s.allow_local_network_downloads = !s.allow_local_network_downloads;
                    });
                },
            ),
        )))
        .child(div().h(px(14.)))
        .child(section_label(tr(loc, TextKey::McpSection), palette))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::McpEnabledLabel),
                    Some(tr(loc, TextKey::McpEnabledDesc)),
                    true,
                    palette,
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(status_pill(
                            if settings.mcp_enabled {
                                tr(loc, TextKey::McpStatusEnabled)
                            } else {
                                tr(loc, TextKey::McpStatusDisabled)
                            },
                            settings.mcp_enabled,
                            palette,
                        ))
                        .child(prism_toggle(
                            state,
                            cx,
                            "sec-mcp-enabled",
                            settings.mcp_enabled,
                            palette,
                            move |_, cx| {
                                apply_setting_update(&st_mcp, &ipc_mcp, cx, |s| {
                                    s.mcp_enabled = !s.mcp_enabled;
                                });
                            },
                        )),
                ))
                .child(setting_row(
                    tr(loc, TextKey::McpSnippetLabel),
                    Some(tr(loc, TextKey::McpSnippetDesc)),
                    true,
                    palette,
                    div()
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .bg(palette.accent)
                        .hover(move |s| s.bg(palette.accent_hover))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .type_body()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.on_accent)
                        .a11y(
                            state,
                            cx,
                            loc,
                            palette,
                            "btn-copy-mcp-config",
                            true,
                            move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    mcp_snippet_copy.clone(),
                                ));
                                st_copy.update(cx, |s, cx| {
                                    s.push_success_toast(
                                        tr(loc, TextKey::McpConfigCopied).to_string(),
                                    );
                                    cx.notify();
                                });
                            },
                        )
                        .child(app_icon(AppIcon::Copy, 12.0, palette.on_accent))
                        .child(tr(loc, TextKey::CopyMcpConfig)),
                ))
                .child(
                    div()
                        .w_full()
                        .my_2()
                        .p_2p5()
                        .rounded_lg()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .font_family(FONT_MONO)
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(mcp_snippet),
                ),
        )
        .child(div().h(px(14.)))
        .child(section_label(
            tr(loc, TextKey::ActiveProtectionsSection),
            palette,
        ))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::DpapiVaultLabel),
                    Some(tr(loc, TextKey::DpapiVaultDesc)),
                    true,
                    palette,
                    status_pill(tr(loc, TextKey::StatusActive), true, palette),
                ))
                .child(setting_row(
                    tr(loc, TextKey::CrossOriginStripLabel),
                    Some(tr(loc, TextKey::CrossOriginStripDesc)),
                    true,
                    palette,
                    status_pill(tr(loc, TextKey::StatusActive), true, palette),
                ))
                .child(setting_row(
                    tr(loc, TextKey::NamedPipeWsAuthLabel),
                    Some(tr(loc, TextKey::NamedPipeWsAuthDesc)),
                    false,
                    palette,
                    status_pill(tr(loc, TextKey::StatusActive), true, palette),
                )),
        )
}

fn render_shortcuts_tab(loc: Locale, palette: AppPalette) -> impl IntoElement {
    let items = [
        (tr(loc, TextKey::ShortcutAddUrl), "Ctrl + N"),
        (tr(loc, TextKey::ShortcutFocusSearch), "Ctrl + K / Ctrl + F"),
        (tr(loc, TextKey::ShortcutTogglePause), "Space"),
        (tr(loc, TextKey::ShortcutRemoveSelected), "Delete"),
        (tr(loc, TextKey::ShortcutOpenSettings), "Ctrl + ,"),
        (tr(loc, TextKey::ShortcutCloseDialog), "Escape"),
    ];

    let mut card = card_box(palette);
    for (idx, (label, keys)) in items.iter().enumerate() {
        card = card.child(setting_row(
            label,
            None,
            idx + 1 < items.len(),
            palette,
            div()
                .px_2()
                .py_0p5()
                .rounded_md()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border)
                .font_family(FONT_MONO)
                .type_body()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.readable_secondary())
                .child(*keys),
        ));
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(tab_header(
            tr(loc, TextKey::TabKeyboardShortcuts),
            tr(loc, TextKey::ShortcutsSubtitle),
            palette,
        ))
        .child(card)
}

fn render_about_tab(
    state: &Entity<AppState>,
    settings: &AppSettings,
    loc: Locale,
    ipc: &IpcClient,
    palette: AppPalette,
    cx: &App,
) -> impl IntoElement {
    let st = state.read(cx);
    let checking = st.checking_updates;
    let installing = st.installing_update;
    let update_info = st.update_info.clone();
    let update_error = st.update_error.clone();

    let st_auto = state.clone();
    let ipc_auto = ipc.clone();
    let auto_checked = settings.auto_check_updates;

    let st_chk = state.clone();
    let ipc_chk = ipc.clone();

    let mut updates_card = card_box(palette)
        .child(setting_row(
            tr(loc, TextKey::AutoCheckUpdatesLabel),
            Some(tr(loc, TextKey::AutoCheckUpdatesDesc)),
            true,
            palette,
            prism_toggle(
                state,
                cx,
                "upd-auto-check",
                auto_checked,
                palette,
                move |_, cx| {
                    apply_setting_update(&st_auto, &ipc_auto, cx, |s| {
                        s.auto_check_updates = !s.auto_check_updates;
                    });
                },
            ),
        ))
        .child(setting_row(
            tr(loc, TextKey::UpdatesSection),
            Some(tr(loc, TextKey::UpdateSha256VerifiedDesc)),
            update_info.is_some() || update_error.is_some(),
            palette,
            div()
                .px_3()
                .py_1p5()
                .rounded_lg()
                .bg(palette.accent)
                .hover(move |s| s.bg(palette.accent_hover))
                .type_body()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.on_accent)
                .a11y(
                    state,
                    cx,
                    loc,
                    palette,
                    "btn-check-updates",
                    !checking && !installing,
                    move |_, cx| {
                        if checking || installing {
                            return;
                        }
                        st_chk.update(cx, |s, cx| {
                            s.checking_updates = true;
                            s.update_error = None;
                            cx.notify();
                        });
                        ipc_chk.send(DaemonCommand::CheckForUpdates {
                            include_skipped: true,
                        });
                    },
                )
                .child(if checking {
                    tr(loc, TextKey::CheckingUpdatesBtn)
                } else {
                    tr(loc, TextKey::CheckForUpdatesBtn)
                }),
        ));

    if let Some(err) = update_error {
        updates_card = updates_card.child(
            div()
                .py_2()
                .type_body()
                .text_color(palette.danger)
                .child(err),
        );
    }

    if let Some(info) = update_info {
        if info.update_available {
            let can_install = info.installer_url.is_some() && info.checksums_url.is_some();
            let info_install = info.clone();
            let st_inst = state.clone();
            let ipc_inst = ipc.clone();

            let skip_ver = info.latest_version.clone();
            let st_skip = state.clone();
            let ipc_skip = ipc.clone();

            let mut details = div().py_2p5().flex().flex_col().gap_2().child(
                div().flex().items_center().justify_between().gap_2().child(
                    div()
                        .type_body()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.accent_text)
                        .child(format!(
                            "{}: v{} → v{}",
                            tr(loc, TextKey::UpdateAvailableTitle),
                            info.current_version,
                            info.latest_version
                        )),
                ),
            );

            if let Some(notes) = info.release_notes.as_deref() {
                let preview: String = notes.chars().take(220).collect();
                details = details.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(preview),
                );
            }

            if !can_install {
                details = details.child(
                    div()
                        .type_body()
                        .text_color(palette.warn_text)
                        .child(tr(loc, TextKey::UpdateNoInstallerAsset)),
                );
            } else {
                details = details.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .px_3()
                                .py_1p5()
                                .rounded_lg()
                                .bg(palette.ok_text)
                                .type_body()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.on_accent)
                                .a11y(
                                    state,
                                    cx,
                                    loc,
                                    palette,
                                    "btn-install-update",
                                    !installing,
                                    move |_, cx| {
                                        if installing {
                                            return;
                                        }
                                        st_inst.update(cx, |s, cx| {
                                            s.installing_update = true;
                                            s.update_error = None;
                                            cx.notify();
                                        });
                                        ipc_inst.send(DaemonCommand::DownloadAndInstallUpdate {
                                            info: info_install.clone(),
                                        });
                                    },
                                )
                                .child(if installing {
                                    tr(loc, TextKey::UpdateInstallingBtn)
                                } else {
                                    tr(loc, TextKey::UpdateDownloadInstallBtn)
                                }),
                        )
                        .child(
                            div()
                                .px_2p5()
                                .py_1p5()
                                .rounded_lg()
                                .bg(palette.surface_elevated)
                                .border_1()
                                .border_color(palette.border)
                                .type_body()
                                .text_color(palette.readable_secondary())
                                .a11y(
                                    state,
                                    cx,
                                    loc,
                                    palette,
                                    "btn-skip-update",
                                    true,
                                    move |_, cx| {
                                        ipc_skip.send(DaemonCommand::SkipUpdateVersion {
                                            version: Some(skip_ver.clone()),
                                        });
                                        st_skip.update(cx, |s, cx| {
                                            s.settings.skipped_update_version =
                                                Some(skip_ver.clone());
                                            s.update_info = None;
                                            cx.notify();
                                        });
                                    },
                                )
                                .child(tr(loc, TextKey::UpdateSkipVersionBtn)),
                        ),
                );
            }

            updates_card = updates_card.child(details);
        } else {
            updates_card = updates_card.child(
                div()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .type_body()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.ok_text)
                    .child(app_icon(AppIcon::Check, ICON_SM, palette.ok_text))
                    .child(tr(loc, TextKey::UpdateUpToDate)),
            );
        }
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_4()
        .child(tab_header(
            tr(loc, TextKey::TabAbout),
            tr(loc, TextKey::AboutSubtitle),
            palette,
        ))
        .child(
            card_box(palette)
                .child(setting_row(
                    tr(loc, TextKey::AboutVersionLabel),
                    Some(tr(loc, TextKey::AboutVersionDesc)),
                    true,
                    palette,
                    div()
                        .type_body()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.accent_text)
                        .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                ))
                .child(setting_row(
                    tr(loc, TextKey::AboutArchLabel),
                    Some(tr(loc, TextKey::AboutArchDesc)),
                    true,
                    palette,
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child("Split-Process"),
                ))
                .child(setting_row(
                    tr(loc, TextKey::AboutProtocolLabel),
                    Some(tr(loc, TextKey::AboutProtocolDesc)),
                    false,
                    palette,
                    div()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .child(format!("v{PROTOCOL_VERSION}")),
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(section_label(tr(loc, TextKey::UpdatesSection), palette))
                .child(updates_card),
        )
}

struct DetectedBrowser {
    name: &'static str,
    exe_path: Option<PathBuf>,
    extensions_url: &'static str,
    is_firefox: bool,
}

fn resolve_extension_dir(is_firefox: bool) -> Option<PathBuf> {
    let packaged_name = if is_firefox {
        "extension-firefox"
    } else {
        "extension-chrome"
    };
    let dev_subpath = if is_firefox {
        PathBuf::from("extension").join("dist").join("firefox")
    } else {
        PathBuf::from("extension").join("dist").join("chrome")
    };

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join(packaged_name));
            for ancestor in exe_dir.ancestors().take(4) {
                candidates.push(ancestor.join(&dev_subpath));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(&dev_subpath));
        candidates.push(cwd.join(packaged_name));
    }

    candidates
        .into_iter()
        .find(|dir| dir.join("manifest.json").is_file())
}

fn resolve_extension_source_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        for ancestor in exe_dir.ancestors().take(5) {
            candidates.push(ancestor.join("extension"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("extension"));
    }
    candidates.into_iter().find(|dir| {
        dir.join("package.json").is_file() && dir.join("scripts").join("build.mjs").is_file()
    })
}

fn read_extension_version(ext_dir: Option<&PathBuf>) -> Option<String> {
    let raw = std::fs::read_to_string(ext_dir?.join("manifest.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("version")
        .and_then(|s| s.as_str())
        .map(|ver| format!("v{ver}"))
}

fn find_exe_in_path_local(binary_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn inspect_local_media_tools_fallback() -> MediaToolsStatus {
    let tools_dir = std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("MagicDown").join("tools"))
        .unwrap_or_else(|| PathBuf::from(".magicdown/tools"));

    let check = |name: &str| {
        let managed = tools_dir.join(name);
        if managed.is_file() && tools_dir.join("checksums.json").is_file() {
            MediaToolInfo {
                source: MediaToolSource::Managed,
                path: Some(managed.display().to_string()),
            }
        } else if let Some(sys) = find_exe_in_path_local(name) {
            MediaToolInfo {
                source: MediaToolSource::SystemPath,
                path: Some(sys.display().to_string()),
            }
        } else {
            MediaToolInfo {
                source: MediaToolSource::Missing,
                path: None,
            }
        }
    };

    MediaToolsStatus {
        ytdlp: check("yt-dlp.exe"),
        ffmpeg: check("ffmpeg.exe"),
        deno: check("deno.exe"),
        tools_dir,
    }
}

fn detect_installed_browsers() -> Vec<DetectedBrowser> {
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    let pf86 =
        std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();

    let first_existing = |paths: &[String]| paths.iter().map(PathBuf::from).find(|p| p.is_file());

    vec![
        DetectedBrowser {
            name: "Google Chrome",
            exe_path: first_existing(&[
                format!(r"{pf}\Google\Chrome\Application\chrome.exe"),
                format!(r"{pf86}\Google\Chrome\Application\chrome.exe"),
                format!(r"{local}\Google\Chrome\Application\chrome.exe"),
            ]),
            extensions_url: "chrome://extensions",
            is_firefox: false,
        },
        DetectedBrowser {
            name: "Microsoft Edge",
            exe_path: first_existing(&[
                format!(r"{pf86}\Microsoft\Edge\Application\msedge.exe"),
                format!(r"{pf}\Microsoft\Edge\Application\msedge.exe"),
            ]),
            extensions_url: "edge://extensions",
            is_firefox: false,
        },
        DetectedBrowser {
            name: "Brave",
            exe_path: first_existing(&[
                format!(r"{pf}\BraveSoftware\Brave-Browser\Application\brave.exe"),
                format!(r"{local}\BraveSoftware\Brave-Browser\Application\brave.exe"),
            ]),
            extensions_url: "brave://extensions",
            is_firefox: false,
        },
        DetectedBrowser {
            name: "Vivaldi",
            exe_path: first_existing(&[
                format!(r"{local}\Vivaldi\Application\vivaldi.exe"),
                format!(r"{pf}\Vivaldi\Application\vivaldi.exe"),
            ]),
            extensions_url: "vivaldi://extensions",
            is_firefox: false,
        },
        DetectedBrowser {
            name: "Opera",
            exe_path: first_existing(&[format!(r"{local}\Programs\Opera\opera.exe")]),
            extensions_url: "opera://extensions",
            is_firefox: false,
        },
        DetectedBrowser {
            name: "Mozilla Firefox",
            exe_path: first_existing(&[
                format!(r"{pf}\Mozilla Firefox\firefox.exe"),
                format!(r"{pf86}\Mozilla Firefox\firefox.exe"),
            ]),
            extensions_url: "about:debugging#/runtime/this-firefox",
            is_firefox: true,
        },
    ]
}

fn status_pill(label: &'static str, ok: bool, palette: AppPalette) -> impl IntoElement {
    div()
        .px_2()
        .py_0p5()
        .rounded_md()
        .bg(if ok { palette.ok_soft } else { palette.bg })
        .border_1()
        .border_color(if ok {
            palette.ok.opacity(0.30)
        } else {
            palette.border
        })
        .flex()
        .items_center()
        .gap_1()
        .type_body()
        .font_weight(FontWeight::MEDIUM)
        .text_color(if ok {
            palette.ok_text
        } else {
            palette.readable_secondary()
        })
        .child(app_icon(
            if ok {
                AppIcon::CircleCheck
            } else {
                AppIcon::Minus
            },
            11.0,
            if ok {
                palette.ok_text
            } else {
                palette.text_muted
            },
        ))
        .child(label)
}

pub fn prism_stepper(
    state: &Entity<AppState>,
    cx: &App,
    loc: Locale,
    surface: crate::a11y::Surface,
    id_prefix: &'static str,
    context: impl Into<SharedString>,
    value: u8,
    palette: AppPalette,
    on_dec: impl Fn(&mut Window, &mut App) + 'static,
    on_inc: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let context: SharedString = context.into();
    let dec_name: SharedString = format!("{} {context}", tr(loc, TextKey::DecreaseValue)).into();
    let inc_name: SharedString = format!("{} {context}", tr(loc, TextKey::IncreaseValue)).into();
    div()
        .p_0p5()
        .rounded_lg()
        .bg(palette.bg)
        .border_1()
        .border_color(palette.border)
        .flex()
        .items_center()
        .gap_1()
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
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("{id_prefix}-dec")),
                    dec_name,
                    surface.base(),
                    true,
                    on_dec,
                )
                .child(app_icon(AppIcon::Minus, 12.0, palette.text_secondary)),
        )
        .child(
            div()
                .w(px(28.))
                .text_center()
                .font_family(FONT_MONO)
                .type_body()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text)
                .child(value.to_string()),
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
                    state,
                    cx,
                    palette,
                    SharedString::from(format!("{id_prefix}-inc")),
                    inc_name,
                    surface.base(),
                    true,
                    on_inc,
                )
                .child(app_icon(AppIcon::Plus, 12.0, palette.text_secondary)),
        )
}

/// Switch with a 24 px hit target around the 22 px visual track. Named from the control
/// manifest, focusable, and activated by click, Enter or Space.
pub fn prism_toggle(
    state: &Entity<AppState>,
    cx: &App,
    id: &'static str,
    checked: bool,
    palette: AppPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let mut track = div()
        .w(px(38.))
        .h(px(22.))
        .p(px(2.))
        .rounded_full()
        .bg(if checked {
            palette.accent
        } else {
            palette.surface_elevated
        })
        .border_1()
        .border_color(if checked {
            palette.accent_hover
        } else {
            palette.border
        })
        .flex()
        .items_center()
        .justify_end()
        .child(div().w(px(16.)).h(px(16.)).rounded_full().bg(palette.bg));
    if !checked {
        track = track.justify_start();
    }
    div()
        .w(px(38.))
        .h(px(24.))
        .flex()
        .items_center()
        .a11y(
            state,
            cx,
            state.read(cx).locale(),
            palette,
            id,
            true,
            on_click,
        )
        .child(track)
}


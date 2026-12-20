//! The one add-download form used by both the in-app Add dialog (`views/add_modal.rs`) and
//! the floating capture popup (`views/capture_popup.rs`).
//!
//! Sharing the field component set is what keeps "add a download" one job with one quality
//! level: URL, save folder (with picker), category, note and file name render, validate and
//! reset the same way on both surfaces. Every field also shares the focus contract: the
//! bordered box rings itself when its gpui-component `Input` owns focus.

use crate::a11y::{ControlExt, Surface};
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, app_icon};
use crate::state::AppState;
use crate::theme::{AppPalette, FONT_MONO, TypographyExt, category_label, category_visual};
use gpui::*;
use gpui_component::input::{Input, InputState};
use gpui_component::{Sizable, Size};
use magicdown_protocol::DownloadCategory;

/// Horizontal border + `px_3` padding of the Browse button (logical px).
pub const BROWSE_BUTTON_CHROME_X: f32 = 2.0 + 24.0;
/// Fits the wider (Vietnamese) "Chọn thư mục…" label with room to spare so the
/// button never ellipsizes its label at the popup's narrowest width.
pub const BROWSE_BUTTON_MIN_WIDTH: f32 = 124.0;

/// Icon + chevron + gaps + `px_2p5` padding + border of the category trigger.
pub const CATEGORY_TRIGGER_CHROME_X: f32 = 2.0 + 20.0 + 12.0 + 11.0 + 16.0;
/// Fits every category label with slack; the "detected automatically" label is wider.
pub const CATEGORY_TRIGGER_MIN_WIDTH: f32 = 144.0;
pub const CATEGORY_AUTO_TRIGGER_MIN_WIDTH: f32 = 224.0;

/// Sanity bound that keeps a pasted URL inside a single IPC frame (`MAX_IPC_FRAME_BYTES`)
/// while staying far above any real signed URL.
const MAX_DOWNLOAD_URL_LEN: usize = 64 * 1024;

/// Which window the shared form is drawn in. It only changes control ids (one stable focus
/// handle per window) and the tab band those controls sort into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormSurface {
    Add,
    Capture,
}

impl FormSurface {
    fn id(self, suffix: &str) -> SharedString {
        match self {
            FormSurface::Add => SharedString::from(format!("add-form-{suffix}")),
            FormSurface::Capture => SharedString::from(format!("capture-form-{suffix}")),
        }
    }
}

/// True when `raw` is a complete http(s) URL with a host the daemon can dial.
///
/// Deliberately stricter than "non-empty": a scheme with no host, a space in the authority,
/// or a bare `example` (no dot, not localhost) would only fail later inside the daemon.
/// The daemon stays authoritative: it re-parses and SSRF-checks this text in `add_download`.
pub fn is_valid_download_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_DOWNLOAD_URL_LEN {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &trimmed["https://".len()..]
    } else if lower.starts_with("http://") {
        &trimmed["http://".len()..]
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port.split(':').next().unwrap_or(host_port);
    !host.is_empty()
        && !host.chars().any(char::is_whitespace)
        && (host.eq_ignore_ascii_case("localhost") || host.contains('.'))
}

/// A SHA-256 expectation must be exactly 64 ASCII hex digits; anything else is rejected
/// inline instead of being stored and later sliced in the inspector.
pub fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Inline validation for the URL field: `None` while empty (the button carries the reason),
/// `Some(message)` once the text cannot be dialled.
pub fn url_inline_error(raw: &str, loc: Locale) -> Option<&'static str> {
    if raw.trim().is_empty() || is_valid_download_url(raw) {
        None
    } else {
        Some(tr(loc, TextKey::InvalidUrlInline))
    }
}

fn field_label(palette: AppPalette, label: &'static str) -> Div {
    div()
        .type_body()
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.readable_secondary())
        .child(label)
}

/// A bordered input box that shows the shared focus ring whenever its `Input` owns focus.
/// It tracks the input's own focus handle, so click-to-focus and Tab both light the box up.
fn field_box(
    cx: &App,
    palette: AppPalette,
    input: &Entity<InputState>,
    height: f32,
    mono: bool,
) -> Div {
    let mut element = crate::a11y::input_frame(
        cx,
        palette,
        input,
        div()
            .h(px(height))
            .px_2p5()
            .rounded_lg()
            .bg(palette.bg)
            .border_1()
            .border_color(palette.border)
            .flex()
            .items_center(),
    );
    if mono {
        element = element.font_family(FONT_MONO);
    }
    element
}

/// Label + bordered input row, used for file name.
pub fn filename_field(
    cx: &App,
    loc: Locale,
    palette: AppPalette,
    input: &Entity<InputState>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(field_label(palette, tr(loc, TextKey::AddFilenameLabel)))
        .child(
            field_box(cx, palette, input, 32.0, false).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(input).appearance(false).with_size(Size::XSmall)),
            ),
        )
}

/// URL field with an inline error slot directly under it (never below the scrolling body)
/// and an optional trailing control (the capture popup's copy button).
pub fn url_field(
    cx: &App,
    loc: Locale,
    palette: AppPalette,
    label: TextKey,
    input: &Entity<InputState>,
    value: &str,
    mono: bool,
    // Show the error even for an empty field (the user pressed Start on it).
    force_error: bool,
    trailing: Option<AnyElement>,
) -> Div {
    let error = if force_error && value.trim().is_empty() {
        Some(tr(loc, TextKey::InvalidUrlInline))
    } else {
        url_inline_error(value, loc)
    };
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(field_label(palette, tr(loc, label)))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    field_box(cx, palette, input, 34.0, mono)
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(input).appearance(false).with_size(Size::XSmall)),
                )
                .children(trailing),
        )
        .children(error.map(|message| {
            // On a `bg` pill: Latte `danger` is only 3.5:1 directly on surface0, 4.8:1 on base.
            div()
                .min_w_0()
                .whitespace_normal()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(palette.bg)
                .type_body()
                .text_color(palette.danger)
                .child(message)
        }))
}

/// Save-folder field with the "Browse…" picker shared by both surfaces.
pub fn folder_field(
    state: &Entity<AppState>,
    cx: &App,
    loc: Locale,
    palette: AppPalette,
    surface: FormSurface,
    input: &Entity<InputState>,
    on_browse: impl Fn(&mut Window, &mut App) + 'static,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(field_label(palette, tr(loc, TextKey::CaptureSaveTo)))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    field_box(cx, palette, input, 34.0, true)
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(app_icon(AppIcon::Folder, 13.0, palette.text_muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(input).appearance(false).with_size(Size::XSmall)),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .min_w(px(BROWSE_BUTTON_MIN_WIDTH))
                        .px_3()
                        .py_1p5()
                        .rounded_lg()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .hover(move |s| s.bg(palette.surface_hover))
                        .whitespace_nowrap()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .a11y_dyn(
                            state,
                            cx,
                            palette,
                            surface.id("browse-dir"),
                            tr(loc, TextKey::CaptureBrowse).into(),
                            Surface::AddDialog.base() + 700,
                            true,
                            on_browse,
                        )
                        .child(tr(loc, TextKey::CaptureBrowse)),
                ),
        )
}

/// Label-less multi-line note box, for surfaces that draw their own section header.
pub fn note_input_box(cx: &App, palette: AppPalette, input: &Entity<InputState>) -> Div {
    field_box(cx, palette, input, 64.0, false)
        .items_start()
        .py_1p5()
        .type_body()
        .child(Input::new(input).appearance(false).with_size(Size::XSmall))
}

/// Category picker: one dropdown look for both surfaces. `None` means "let the daemon
/// decide", which is what the Add dialog sends when untouched.
pub fn category_field(
    state: &Entity<AppState>,
    cx: &App,
    loc: Locale,
    palette: AppPalette,
    surface: FormSurface,
    selected: Option<DownloadCategory>,
    open: bool,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    on_select: impl Fn(DownloadCategory, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    let current = selected.unwrap_or(DownloadCategory::Other);
    let (icon, color, _tint, _) = category_visual(current, palette);
    let label = selected
        .map(|category| category_label(loc, category))
        .unwrap_or_else(|| tr(loc, TextKey::AddCategoryAuto));

    let mut entries = div()
        .absolute()
        .top(px(34.))
        .right_0()
        .w(px(196.))
        .occlude()
        .p_1()
        .rounded_lg()
        .bg(palette.bg)
        .border_1()
        .border_color(palette.border)
        .shadow_lg()
        .flex()
        .flex_col()
        .gap_0p5();
    for (index, category) in DownloadCategory::ALL.iter().copied().enumerate() {
        let (entry_icon, entry_color, entry_tint, slug) = category_visual(category, palette);
        let is_selected = selected == Some(category);
        let on_select = on_select.clone();
        entries = entries.child(
            div()
                .px_2()
                .py_1p5()
                .rounded_md()
                .flex()
                .items_center()
                .gap_2()
                .type_body()
                .text_color(if is_selected {
                    palette.text
                } else {
                    palette.readable_secondary()
                })
                .bg(if is_selected {
                    palette.surface_hover
                } else {
                    hsla(0., 0., 0., 0.)
                })
                .hover(move |s| s.bg(palette.surface_hover))
                .a11y_dyn(
                    state,
                    cx,
                    palette,
                    surface.id(&format!("cat-{slug}")),
                    category_label(loc, category).into(),
                    Surface::AddDialog.base() + 720 + index as isize,
                    true,
                    move |window, cx| on_select(category, window, cx),
                )
                .child(
                    div()
                        .w(px(20.))
                        .h(px(20.))
                        .rounded_md()
                        .bg(entry_tint)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(app_icon(entry_icon, 12.0, entry_color)),
                )
                .child(category_label(loc, category)),
        );
    }

    div()
        .relative()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(field_label(palette, tr(loc, TextKey::AddCategoryLabel)))
        .child(
            div()
                .flex()
                .flex_col()
                .items_end()
                .child(
                    div()
                        .flex_shrink_0()
                        .min_w(px(if selected.is_some() {
                            CATEGORY_TRIGGER_MIN_WIDTH
                        } else {
                            CATEGORY_AUTO_TRIGGER_MIN_WIDTH
                        }))
                        .whitespace_nowrap()
                        .px_2p5()
                        .py_1p5()
                        .rounded_lg()
                        .bg(palette.bg)
                        .border_1()
                        .border_color(palette.border)
                        .hover(move |s| s.bg(palette.surface_hover))
                        .flex()
                        .items_center()
                        .gap_2()
                        .type_body()
                        .text_color(palette.readable_secondary())
                        .a11y_dyn(
                            state,
                            cx,
                            palette,
                            surface.id("category-select"),
                            tr(loc, TextKey::AddCategoryLabel).into(),
                            Surface::AddDialog.base() + 710,
                            true,
                            on_toggle,
                        )

                        .child(app_icon(icon, 12.0, color))
                        .child(label)
                        .child(app_icon(AppIcon::ChevronsUpDown, 12.0, palette.text_muted)),
                )
                // Deferred so the menu paints above the fields below it and wins hit-testing.
                .children(open.then(|| deferred(entries))),
        )
}

#[cfg(test)]
mod tests {
    // Explicit imports: a glob import here brings the whole GPUI element builder surface
    // into the test module, which makes rustc exhaust its recursion budget on `#[test]`.
    use super::{
        BROWSE_BUTTON_CHROME_X, BROWSE_BUTTON_MIN_WIDTH, CATEGORY_AUTO_TRIGGER_MIN_WIDTH,
        CATEGORY_TRIGGER_CHROME_X, CATEGORY_TRIGGER_MIN_WIDTH, is_valid_download_url,
        url_inline_error,
    };
    use crate::i18n::{Locale, TextKey, tr};
    use crate::text_metrics::BODY_ADVANCE;
    use crate::views::capture_popup::CAPTURE_POPUP_MIN_WIDTH;
    use magicdown_protocol::DownloadCategory;

    #[test]
    fn complete_http_urls_are_accepted() {
        assert!(is_valid_download_url("https://example.com/file.zip"));
        assert!(is_valid_download_url("  http://example.com/a?b=c#d  "));
        assert!(is_valid_download_url("HTTP://EXAMPLE.COM/FILE"));
        assert!(is_valid_download_url("http://192.168.1.1:8080/file"));
        assert!(is_valid_download_url("https://localhost:3000/api"));
        assert!(is_valid_download_url("https://user:pass@example.com/file"));
    }

    #[test]
    fn incomplete_or_unsupported_urls_are_rejected() {
        assert!(!is_valid_download_url(""));
        assert!(!is_valid_download_url("   "));
        assert!(!is_valid_download_url("example.com/file.zip"));
        assert!(!is_valid_download_url("ftp://example.com/file.zip"));
        assert!(!is_valid_download_url("https://"));
        assert!(!is_valid_download_url("https exa mple.com/file"));
        assert!(!is_valid_download_url("https://example/file"));
    }

    #[test]
    fn absurdly_long_urls_are_rejected_before_they_reach_the_ipc_frame() {
        let base = "https://example.com/";
        let long = format!("{base}{}", "a".repeat(super::MAX_DOWNLOAD_URL_LEN));
        assert!(!is_valid_download_url(&long));
        let fits = format!(
            "{base}{}",
            "a".repeat(super::MAX_DOWNLOAD_URL_LEN - base.len())
        );
        assert!(is_valid_download_url(&fits));
    }

    #[test]
    fn inline_error_only_appears_for_unusable_text() {
        let loc = Locale::En;
        assert_eq!(url_inline_error("", loc), None);
        assert_eq!(url_inline_error("https://example.com/x", loc), None);
        let message = url_inline_error("not a url", loc);
        assert_eq!(message, Some(tr(loc, TextKey::InvalidUrlInline)));
    }

    /// Conservative advance per character; real Geist is narrower, so a label that fits
    /// this bound cannot ellipsize on the rendered popup.
    fn conservative_width(text: &str) -> f32 {
        text.chars().count() as f32 * BODY_ADVANCE
    }

    #[test]
    fn browse_button_fits_both_locales_at_the_popup_minimum_width() {
        // Capture body content width: popup minus frame and BODY_PAD_X on both sides.
        let row_width = CAPTURE_POPUP_MIN_WIDTH - 2.0 - 2.0 * 20.0;
        let row_gap = 6.0; // gap_1p5
        let min_input_width = 120.0;
        for loc in [Locale::En, Locale::Vi] {
            let label = tr(loc, TextKey::CaptureBrowse);
            let required = conservative_width(label) + BROWSE_BUTTON_CHROME_X;
            assert!(
                BROWSE_BUTTON_MIN_WIDTH >= required,
                "{loc:?} browse label {label:?} needs {required}px, min is {BROWSE_BUTTON_MIN_WIDTH}px"
            );
            assert!(
                BROWSE_BUTTON_MIN_WIDTH + row_gap + min_input_width <= row_width,
                "{loc:?} browse row leaves too little room for the folder field at {CAPTURE_POPUP_MIN_WIDTH}px"
            );
        }
    }

    #[test]
    fn expected_sha256_requires_64_ascii_hex_characters() {
        assert!(super::is_valid_sha256_hex(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789ABCDEF"
        ));
        assert!(!super::is_valid_sha256_hex(""));
        assert!(!super::is_valid_sha256_hex("deadbeef"));
        assert!(!super::is_valid_sha256_hex(&"a".repeat(63)));
        assert!(!super::is_valid_sha256_hex(&"a".repeat(65)));
        assert!(!super::is_valid_sha256_hex(&format!("{}é", "a".repeat(62))));
    }

    #[test]
    fn category_trigger_fits_every_label_without_shrinking() {
        let row_width = CAPTURE_POPUP_MIN_WIDTH - 2.0 - 2.0 * 20.0;
        let label_chrome = conservative_width(tr(Locale::En, TextKey::AddCategoryLabel)) + 12.0;
        for loc in [Locale::En, Locale::Vi] {
            for category in DownloadCategory::ALL {
                let label = crate::theme::category_label(loc, category);
                let required = conservative_width(label) + CATEGORY_TRIGGER_CHROME_X;
                assert!(
                    CATEGORY_TRIGGER_MIN_WIDTH >= required,
                    "{loc:?} category {label:?} needs {required}px, min is {CATEGORY_TRIGGER_MIN_WIDTH}px"
                );
                assert!(CATEGORY_TRIGGER_MIN_WIDTH + label_chrome <= row_width);
            }
            let auto = tr(loc, TextKey::AddCategoryAuto);
            let required = conservative_width(auto) + CATEGORY_TRIGGER_CHROME_X;
            assert!(
                CATEGORY_AUTO_TRIGGER_MIN_WIDTH >= required,
                "{loc:?} auto category label {auto:?} needs {required}px"
            );
            assert!(CATEGORY_AUTO_TRIGGER_MIN_WIDTH + label_chrome <= row_width);
        }
    }
}
